module Drain_fsm (
  input wire ap_clk,
  input wire ap_rst_n,
  input wire ap_start,
  output wire ap_done,
  output wire ap_ready,
  output wire ap_idle,
  output wire Store_0__ap_start,
  input wire Store_0__ap_ready,
  input wire Store_0__ap_done,
  input wire Store_0__ap_idle,
  output wire Store_0__is_done,
  input wire [63:0] Store_0__dst_offset_in,
  output wire [63:0] Store_0__dst_offset,
  input wire [31:0] Store_0__n_in,
  output wire [31:0] Store_0__n,
  output wire TurnIn_0__ap_start,
  input wire TurnIn_0__ap_ready,
  input wire TurnIn_0__ap_done,
  input wire TurnIn_0__ap_idle,
  output wire TurnIn_0__is_done,
  input wire [31:0] TurnIn_0__n_in,
  output wire [31:0] TurnIn_0__n
);

reg [63:0] Store_0__dst_offset_reg;
reg [31:0] Store_0__n_reg;
reg [31:0] TurnIn_0__n_reg;
wire __tapa_start_q;
wire __tapa_done_q;

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) Store_0__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(Store_0__ap_done),
  .child_ready(Store_0__ap_ready),
  .child_idle(Store_0__ap_idle),
  .child_start(Store_0__ap_start),
  .completion(Store_0__is_done)
);

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) TurnIn_0__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(TurnIn_0__ap_done),
  .child_ready(TurnIn_0__ap_ready),
  .child_idle(TurnIn_0__ap_idle),
  .child_start(TurnIn_0__ap_start),
  .completion(TurnIn_0__is_done)
);

(* keep_hierarchy = "no" *) tapa_global_controller #(
  .DISTRIBUTED(0)
) __tapa_state (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(ap_start),
  .children_done((Store_0__is_done && TurnIn_0__is_done)),
  .children_clear(1'b1),
  .launch_start(__tapa_start_q),
  .launch_release(__tapa_done_q),
  .fabric_reset_n(),
  .ap_done(ap_done),
  .ap_ready(ap_ready),
  .ap_idle(ap_idle)
);

assign Store_0__dst_offset = Store_0__dst_offset_reg;
assign Store_0__n = Store_0__n_reg;
assign TurnIn_0__n = TurnIn_0__n_reg;
always @(posedge ap_clk) begin
  Store_0__dst_offset_reg <= Store_0__dst_offset_in;
end

always @(posedge ap_clk) begin
  Store_0__n_reg <= Store_0__n_in;
end

always @(posedge ap_clk) begin
  TurnIn_0__n_reg <= TurnIn_0__n_in;
end

endmodule //Drain_fsm
