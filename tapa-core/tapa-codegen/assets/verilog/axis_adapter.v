`default_nettype none

module axis_to_stream_adapter #(
  parameter DATA_WIDTH = 32,
  parameter AXIS_WIDTH = ((DATA_WIDTH + 7) / 8) * 8
) (
  input  wire                  clk,
  input  wire                  reset,
  input  wire [AXIS_WIDTH-1:0] s_axis_tdata,
  input  wire                  s_axis_tvalid,
  output wire                  s_axis_tready,
  input  wire                  s_axis_tlast,

  output wire [DATA_WIDTH:0]   m_stream_dout,
  output wire                  m_stream_empty_n,
  input  wire                  m_stream_read
);

  // A wide PLIO element spans an integral number of beats, low word first.
  // Only the final handshake writes the FIFO and supplies the element's TLAST.
  wire [DATA_WIDTH:0] stream_payload;
  wire                push;
  generate
    if (DATA_WIDTH <= AXIS_WIDTH) begin : single_beat
      assign stream_payload = {s_axis_tlast, s_axis_tdata[DATA_WIDTH-1:0]};
      assign push = s_axis_tvalid;
    end else begin : multi_beat
      localparam BEATS = DATA_WIDTH / AXIS_WIDTH;
      localparam COUNT_WIDTH = $clog2(BEATS);
      localparam integer LAST = BEATS - 1;
      reg [COUNT_WIDTH-1:0] beat;
      wire last_beat = beat == LAST[COUNT_WIDTH-1:0];
      reg [DATA_WIDTH-AXIS_WIDTH-1:0] partial;
      wire [DATA_WIDTH-1:0] assembled = {s_axis_tdata, partial};

      assign stream_payload = {s_axis_tlast, assembled};
      assign push = s_axis_tvalid && last_beat;
      always @(posedge clk) begin
        if (reset) begin
          beat <= 0;
        end else if (s_axis_tvalid && s_axis_tready) begin
          partial <= assembled[DATA_WIDTH-1:AXIS_WIDTH];
          beat <= last_beat ? 0 : beat + 1'b1;
        end
      end
    end
  endgenerate

  fifo #(
    .DATA_WIDTH(DATA_WIDTH + 1),
    .ADDR_WIDTH(1),
    .DEPTH(2)
  ) fifo_unit (
    .clk        (clk),
    .reset      (reset),
    .if_full_n  (s_axis_tready),
    .if_write_ce(1'b1),
    .if_write   (push),
    .if_din     (stream_payload),
    .if_empty_n (m_stream_empty_n),
    .if_read_ce (1'b1),
    .if_read    (m_stream_read),
    .if_dout    (m_stream_dout)
  );

endmodule

module stream_to_axis_adapter #(
  parameter DATA_WIDTH = 32,
  parameter AXIS_WIDTH = ((DATA_WIDTH + 7) / 8) * 8
) (
  input  wire                  clk,
  input  wire                  reset,
  input  wire [DATA_WIDTH:0]   s_stream_din,
  output wire                  s_stream_full_n,
  input  wire                  s_stream_write,

  output wire [AXIS_WIDTH-1:0] m_axis_tdata,
  output wire                  m_axis_tvalid,
  input  wire                  m_axis_tready,
  output wire                  m_axis_tlast
);

  wire [DATA_WIDTH:0] axis_payload;
  wire                pop;

  fifo #(
    .DATA_WIDTH(DATA_WIDTH + 1),
    .ADDR_WIDTH(1),
    .DEPTH(2)
  ) fifo_unit (
    .clk        (clk),
    .reset      (reset),
    .if_full_n  (s_stream_full_n),
    .if_write_ce(1'b1),
    .if_write   (s_stream_write),
    .if_din     (s_stream_din),
    .if_empty_n (m_axis_tvalid),
    .if_read_ce (1'b1),
    .if_read    (pop),
    .if_dout    (axis_payload)
  );

  generate
    if (DATA_WIDTH <= AXIS_WIDTH) begin : single_beat
      assign pop = m_axis_tready;
      assign m_axis_tlast = axis_payload[DATA_WIDTH];
      assign m_axis_tdata = {{(AXIS_WIDTH-DATA_WIDTH){1'b0}},
                             axis_payload[DATA_WIDTH-1:0]};
    end else begin : multi_beat
      // The FIFO holds this element until the last beat is accepted.
      localparam BEATS = DATA_WIDTH / AXIS_WIDTH;
      localparam COUNT_WIDTH = $clog2(BEATS);
      localparam integer LAST = BEATS - 1;
      reg [COUNT_WIDTH-1:0] beat;
      wire last_beat = beat == LAST[COUNT_WIDTH-1:0];
      assign pop = m_axis_tready && last_beat;
      assign m_axis_tlast = axis_payload[DATA_WIDTH] && last_beat;
      assign m_axis_tdata = axis_payload[beat*AXIS_WIDTH +: AXIS_WIDTH];
      always @(posedge clk) begin
        if (reset) begin
          beat <= 0;
        end else if (m_axis_tvalid && m_axis_tready) begin
          beat <= last_beat ? 0 : beat + 1'b1;
        end
      end
    end
  endgenerate

endmodule

`default_nettype wire
