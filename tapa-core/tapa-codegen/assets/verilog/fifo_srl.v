`default_nettype none

// first-word fall-through (FWFT) FIFO using shift register LUT
// based on HLS generated code
module fifo_srl #(
  parameter MEM_STYLE  = "shiftreg",
  parameter DATA_WIDTH = 32,
  parameter ADDR_WIDTH = 5,
  parameter DEPTH      = 32,
  parameter EARLY_BACKPRESSURE = 0,
  parameter GRACE_PERIOD = 0
) (
  input wire clk,
  input wire reset,

  // write
  output wire                  if_full_n,
  input  wire                  if_write_ce,
  input  wire                  if_write,
  input  wire [DATA_WIDTH-1:0] if_din,

  // read
  output wire                  if_empty_n,
  input  wire                  if_read_ce,
  input  wire                  if_read,
  output wire [DATA_WIDTH-1:0] if_dout
);

  localparam REAL_DEPTH = DEPTH < 4 ? 4 : DEPTH;
  localparam REAL_ADDR_WIDTH = $clog2(REAL_DEPTH) + 1;
  localparam Early = EARLY_BACKPRESSURE != 0;
  localparam Capacity = Early ? REAL_DEPTH : DEPTH;
  localparam Empty = {(REAL_ADDR_WIDTH+1){1'b1}};
  localparam CountWidth = REAL_ADDR_WIDTH < 32 ? 32 : REAL_ADDR_WIDTH + 1;

  // The pointer is the occupancy minus one. A relay tail must absorb
  // writes in flight even after its upstream ready register goes low.
  reg [REAL_ADDR_WIDTH:0] mOutPtr = Early ? Empty : {(REAL_ADDR_WIDTH+1){1'bx}};
  reg internal_empty_n = Early ? 1'b0 : 1'bx;
  reg internal_full_n = Early ? 1'b1 : 1'bx;
  wire [REAL_ADDR_WIDTH:0] mOutPtrMinusOne = mOutPtr - 1'b1;
  wire [REAL_ADDR_WIDTH:0] mOutPtrPlusOne = mOutPtr + 1'b1;
  // Compare in the width of the depth and grace parameters.
  wire [CountWidth-1:0] position = {{(CountWidth-REAL_ADDR_WIDTH-1){1'b0}}, mOutPtr};
  wire push = if_write && if_write_ce && internal_full_n;
  wire pop = if_read && if_read_ce && internal_empty_n;
  wire shrink = pop && !push;
  wire grow = push && !pop;

  assign if_empty_n = internal_empty_n;
  always @(posedge clk) begin
    if (reset) begin
      mOutPtr <= Empty;
      internal_empty_n <= 1'b0;
      internal_full_n <= 1'b1;
    end else if (shrink) begin
      mOutPtr <= mOutPtrMinusOne;
      if (mOutPtr == 0)
        internal_empty_n <= 1'b0;
      internal_full_n <= 1'b1;
    end else if (grow) begin
      mOutPtr <= mOutPtrPlusOne;
      internal_empty_n <= 1'b1;
      if (position == Capacity - 2)
        internal_full_n <= 1'b0;
    end
  end

  wire [REAL_ADDR_WIDTH-1:0] tap;
  generate
    if (Early) begin : relay
      // The relay's registered tap limits fanout on wide channels.
      (* max_fanout = 128 *) reg [REAL_ADDR_WIDTH - 1:0] shiftReg_addr;
      wire [CountWidth-1:0] used = {{(CountWidth-REAL_ADDR_WIDTH-1){1'b0}}, mOutPtrPlusOne};
      reg almost_full_q;
      always @(posedge clk) begin
        almost_full_q <= used > REAL_DEPTH - GRACE_PERIOD - 2;
        if (reset)
          shiftReg_addr <= {REAL_ADDR_WIDTH{1'b0}};
        else if (shrink)
          shiftReg_addr <= mOutPtrMinusOne[REAL_ADDR_WIDTH] ?
              {REAL_ADDR_WIDTH{1'b0}} : mOutPtrMinusOne[REAL_ADDR_WIDTH-1:0];
        else if (grow)
          shiftReg_addr <= mOutPtrPlusOne[REAL_ADDR_WIDTH] ?
              {REAL_ADDR_WIDTH{1'b0}} : mOutPtrPlusOne[REAL_ADDR_WIDTH-1:0];
      end
      assign if_full_n = !almost_full_q;
      assign tap = shiftReg_addr;
    end else begin : direct
      assign if_full_n = internal_full_n;
      assign tap = mOutPtr[REAL_ADDR_WIDTH] ? {REAL_ADDR_WIDTH{1'b0}} : mOutPtr[REAL_ADDR_WIDTH-1:0];
    end
  endgenerate

  wire [DATA_WIDTH-1:0] data;
  fifo_srl_almost_full_internal #(
    .DATA_WIDTH(DATA_WIDTH),
    .ADDR_WIDTH(REAL_ADDR_WIDTH - 1),
    .DEPTH(REAL_DEPTH)
  ) storage (
    .clk(clk), .ce(push), .data(if_din),
    .a(tap[REAL_ADDR_WIDTH-2:0]), .q(data)
  );
  assign if_dout = tap[REAL_ADDR_WIDTH-1] ? {DATA_WIDTH{1'bx}} : data;

endmodule  // fifo_srl

module fifo_srl_almost_full_internal #(
  parameter DATA_WIDTH = 32'd32,
  parameter ADDR_WIDTH = 32'd4,
  parameter DEPTH      = 5'd16
) (
  input  wire                  clk,
  input  wire [DATA_WIDTH-1:0] data,
  input  wire                  ce,
  input  wire [ADDR_WIDTH-1:0] a,
  output wire [DATA_WIDTH-1:0] q
);

  (* shreg_extract = "yes" *) reg [DATA_WIDTH-1:0] mem [0:DEPTH-1];

  integer i;
  always @(posedge clk) begin
    if (ce) begin
      for (i = 0; i < DEPTH - 1; i = i + 1)
        mem[i + 1] <= mem[i];
      mem[0] <= data;
    end
  end

  assign q = mem[a];

endmodule  // fifo_srl_almost_full_internal

`default_nettype wire
