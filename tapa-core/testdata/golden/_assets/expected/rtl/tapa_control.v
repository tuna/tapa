`default_nettype none

(* keep_hierarchy = "yes" *)
module tapa_control_pipeline #(
  parameter WIDTH = 1,
  parameter BODY_LEVEL = 0
) (
  input  wire             clk,
  input  wire [WIDTH-1:0] in_data,
  output wire [WIDTH-1:0] out_data
);
  wire [WIDTH-1:0] body_data [0:BODY_LEVEL];

  (* keep_hierarchy = "yes" *)
  tapa_control_pipeline_stage #(
    .WIDTH(WIDTH)
  ) TAPA_HS_HEAD (
    .clk(clk),
    .in_data(in_data),
    .out_data(body_data[0])
  );

  genvar i;
  generate
    for (i = 0; i < BODY_LEVEL; i = i + 1) begin : TAPA_HS_BODY
      (* keep_hierarchy = "yes" *)
      tapa_control_pipeline_stage #(
        .WIDTH(WIDTH)
      ) TAPA_HS_BODY_REG (
        .clk(clk),
        .in_data(body_data[i]),
        .out_data(body_data[i+1])
      );
    end
  endgenerate

  (* keep_hierarchy = "yes" *)
  tapa_control_pipeline_stage #(
    .WIDTH(WIDTH)
  ) TAPA_HS_TAIL (
    .clk(clk),
    .in_data(body_data[BODY_LEVEL]),
    .out_data(out_data)
  );
endmodule

module tapa_control_pipeline_stage #(
  parameter WIDTH = 1
) (
  input  wire             clk,
  input  wire [WIDTH-1:0] in_data,
  output wire [WIDTH-1:0] out_data
);
  (* keep = "true" *) reg [WIDTH-1:0] data_reg = {WIDTH{1'b0}};

  always @(posedge clk) begin
    data_reg <= in_data;
  end

  assign out_data = data_reg;
endmodule

(* keep_hierarchy = "yes" *)
module tapa_global_controller #(
  parameter FLUSH_CYCLES = 0,
  // Count the low bit separately so an all-ones delay cannot wrap.
  parameter FLUSH_WIDTH = 1 + $clog2((FLUSH_CYCLES >> 1) + 1),
  parameter DISTRIBUTED = 1
) (
  input  wire ap_clk,
  input  wire ap_rst_n,
  input  wire ap_start,
  input  wire children_done,
  input  wire children_clear,
  output wire launch_start,
  output wire launch_release,
  output wire fabric_reset_n,
  output wire ap_done,
  output wire ap_ready,
  output wire ap_idle
);
  localparam [1:0] STATE_IDLE = 2'b00;
  localparam [1:0] STATE_RUNNING = 2'b01;
  localparam [1:0] STATE_RELEASING = 2'b11;
  localparam [1:0] STATE_DONE = 2'b10;

  // The local FSM waits for reset. A routed controller must also
  // initialize its fabric before the first launch.
  reg [1:0] state = DISTRIBUTED ? STATE_IDLE : 2'bxx;
  wire flush_done;
  wire request;
  assign ap_done = (state == STATE_DONE);
  assign ap_ready = ap_done;
  assign ap_idle = (state == STATE_IDLE);
  assign launch_start = ap_idle && children_clear && request;
  assign fabric_reset_n = ap_rst_n & flush_done;

  generate
    if (DISTRIBUTED) begin : TAPA_ROUTED
      reg [FLUSH_WIDTH-1:0] flush_count = FLUSH_CYCLES;
      reg pending_start = 1'b0;
      reg start_armed = 1'b1;
      assign flush_done = flush_count == 0;
      assign request = flush_done && (ap_start || pending_start);
      assign launch_release = (state == STATE_RELEASING);

      // Hold one reasserted request during a round trip. A start
      // held high from the last acceptance is still the same request.
      always @(posedge ap_clk) begin
        if (!ap_rst_n) begin
          flush_count <= FLUSH_CYCLES;
          pending_start <= 1'b0;
          start_armed <= 1'b1;
        end else begin
          if (!flush_done)
            flush_count <= flush_count - 1'b1;
          if (launch_start) begin
            pending_start <= 1'b0;
            start_armed <= ~ap_start;
          end else if (!ap_start) begin
            start_armed <= 1'b1;
          end else if (start_armed) begin
            pending_start <= 1'b1;
            start_armed <= 1'b0;
          end
        end
      end
    end else begin : TAPA_DIRECT
      assign flush_done = 1'b1;
      assign request = ap_start;
      assign launch_release = ap_done;
    end
  endgenerate

  // Local children release together on DONE. A routed release must
  // reach all children and clear their completions before DONE.
  always @(posedge ap_clk) begin
    if (!ap_rst_n)
      state <= STATE_IDLE;
    else if (flush_done) case (state)
      STATE_IDLE: if (launch_start) state <= STATE_RUNNING;
      STATE_RUNNING: if (children_done)
        state <= DISTRIBUTED ? STATE_RELEASING : STATE_DONE;
      STATE_RELEASING: if (DISTRIBUTED && children_clear) state <= STATE_DONE;
      STATE_DONE: state <= STATE_IDLE;
      default: if (DISTRIBUTED) state <= STATE_IDLE;
    endcase
  end
endmodule

(* keep_hierarchy = "yes" *)
module tapa_local_controller #(
  parameter AUTORUN = 0,
  parameter DISTRIBUTED = 1
) (
  input  wire ap_clk,
  input  wire reset_n,
  input  wire launch_start,
  input  wire launch_release,
  input  wire child_done,
  input  wire child_ready,
  input  wire child_idle,
  output wire child_start,
  output wire completion
);
  localparam [1:0] STATE_IDLE = 2'b00;
  localparam [1:0] STATE_RUNNING = 2'b01;
  localparam [1:0] STATE_WAITING = 2'b11;
  localparam [1:0] STATE_DONE = 2'b10;

  generate
    if (AUTORUN != 0) begin : TAPA_AUTORUN
      // Bit zero drives start. Bit one holds one more launch. A launch
      // coincident with a handshake replaces the accepted start.
      reg [1:0] starts = DISTRIBUTED ? 2'b00 : 2'bxx;
      always @(posedge ap_clk) begin
        if (!reset_n)
          starts <= 0;
        else if (starts[0] && child_ready) begin
          if (launch_start)
            starts <= {starts[1], 1'b1};
          else
            starts <= starts >> 1;
        end else if (launch_start)
          starts <= {starts[0], 1'b1};
      end

      assign child_start = starts[0];
      assign completion = 1'b0;
    end else begin : TAPA_NORMAL
      reg [1:0] state = DISTRIBUTED ? STATE_IDLE : 2'bxx;

      always @(posedge ap_clk) begin
        if (!reset_n)
          state <= STATE_IDLE;
        else case (state)
          STATE_IDLE: if (launch_start) state <= STATE_RUNNING;
          STATE_RUNNING: if (child_ready) begin
            if (child_done)
              state <= STATE_DONE;
            else
              state <= STATE_WAITING;
          end
          STATE_WAITING: if (child_done) state <= STATE_DONE;
          STATE_DONE: if (launch_release) state <= STATE_IDLE;
          default: state <= STATE_IDLE;
        endcase
      end

      assign child_start = (state == STATE_RUNNING);
      assign completion = (state == STATE_DONE);
    end
  endgenerate

  wire unused_child_idle = child_idle;
endmodule

`default_nettype wire
