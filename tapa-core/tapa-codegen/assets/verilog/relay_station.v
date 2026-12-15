`default_nettype none

// first-word fall-through (FWFT) FIFO that is friendly for floorplanning
module relay_station #(
    parameter DATA_WIDTH = 32,
    parameter ADDR_WIDTH = 5,
    parameter DEPTH      = 2,
    parameter LEVEL      = 2,
    parameter CONNECT    = 1   // add api to disconnect the relay station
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

  // Reserve room for the writes in flight while backpressure travels
  // upstream and the last accepted elements travel downstream.
  localparam GRACE_PERIOD = LEVEL * 2;
  localparam REAL_DEPTH = GRACE_PERIOD + DEPTH + 4;
  localparam REAL_ADDR_WIDTH = $clog2(REAL_DEPTH);

  genvar i;
  generate
    if (CONNECT > 0) begin
      if (LEVEL > 0) begin
        localparam LAST = LEVEL - 1;
        wire                  ready [LAST:0];
        wire                  valid [LAST:0];
        wire [DATA_WIDTH-1:0] data  [LAST:0];

        assign if_full_n = ready[0];
        assign valid[0] = if_write & ready[0];
        assign data[0] = if_din;

        // Only the tail samples the clock enables. Each intermediate
        // stage registers data and valid forward and ready backward.
        for (i = 0; i < LAST; i = i + 1) begin : inst
          fifo_reg #(.DATA_WIDTH(DATA_WIDTH)) unit (
            .clk(clk), .reset(reset),
            .if_full_n(ready[i]), .if_write_ce(if_write_ce),
            .if_write(valid[i]), .if_din(data[i]),
            .if_empty_n(valid[i+1]), .if_read_ce(if_read_ce),
            .if_read(ready[i+1]), .if_dout(data[i+1])
          );
        end

        (* keep = "true" *) fifo_almost_full #(
          .DATA_WIDTH(DATA_WIDTH),
          .ADDR_WIDTH(REAL_ADDR_WIDTH),
          .DEPTH(REAL_DEPTH),
          .GRACE_PERIOD(GRACE_PERIOD)
        ) tail (
          .clk(clk), .reset(reset),
          .if_full_n(ready[LAST]), .if_write_ce(if_write_ce),
          .if_write(valid[LAST]), .if_din(data[LAST]),
          .if_empty_n(if_empty_n), .if_read_ce(if_read_ce),
          .if_read(if_read), .if_dout(if_dout)
        );
      end else begin
        assign if_full_n = if_read;
        assign if_empty_n = if_write;
        assign if_dout = if_din;
      end
    end else begin
      assign if_full_n = 1'b0;
      assign if_empty_n = 1'b0;
      // Leave if_dout undriven so a disconnected channel can be pruned.
    end
  endgenerate

endmodule   // relay_station

/////////////////////////////////////////////////////////////

module fifo_reg #(
  parameter DATA_WIDTH = 32
) (
  input wire clk,
  input wire reset,

  // write
  (* keep = "true" *)
  output reg                   if_full_n,
  input  wire                  if_write_ce,
  input  wire                  if_write,
  input  wire [DATA_WIDTH-1:0] if_din,

  // read
  (* keep = "true" *)
  output reg                   if_empty_n,
  input  wire                  if_read_ce,
  input  wire                  if_read,
  (* keep = "true" *)
  output reg  [DATA_WIDTH-1:0] if_dout
);

  always @ (posedge clk) begin
    if_dout <= if_din;
    if_empty_n <= if_write;
    if_full_n <= if_read;
  end

endmodule

/////////////////////////////////////////////////////////////////

// first-word fall-through (FWFT) FIFO
module fifo_almost_full #(
  parameter DATA_WIDTH = 32,
  parameter ADDR_WIDTH = 5,
  parameter DEPTH      = 32,
  parameter GRACE_PERIOD = 2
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

  fifo #(
    .DATA_WIDTH(DATA_WIDTH),
    .ADDR_WIDTH(ADDR_WIDTH),
    .DEPTH(DEPTH),
    .EARLY_BACKPRESSURE(1),
    .GRACE_PERIOD(GRACE_PERIOD)
  ) storage (
    .clk(clk), .reset(reset),
    .if_full_n(if_full_n), .if_write_ce(if_write_ce),
    .if_write(if_write), .if_din(if_din),
    .if_empty_n(if_empty_n), .if_read_ce(if_read_ce),
    .if_read(if_read), .if_dout(if_dout)
  );

endmodule  // fifo_almost_full


/////////////////////////////////////////////////////////////////

module fifo_srl_almost_full #(
  parameter MEM_STYLE    = "shiftreg",
  parameter DATA_WIDTH   = 32,
  parameter ADDR_WIDTH   = 4,
  parameter DEPTH        = 16,
  parameter GRACE_PERIOD = 2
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

  fifo_srl #(
    .MEM_STYLE(MEM_STYLE),
    .DATA_WIDTH(DATA_WIDTH),
    .ADDR_WIDTH(ADDR_WIDTH),
    .DEPTH(DEPTH),
    .EARLY_BACKPRESSURE(1),
    .GRACE_PERIOD(GRACE_PERIOD)
  ) storage (
    .clk(clk), .reset(reset),
    .if_full_n(if_full_n), .if_write_ce(if_write_ce),
    .if_write(if_write), .if_din(if_din),
    .if_empty_n(if_empty_n), .if_read_ce(if_read_ce),
    .if_read(if_read), .if_dout(if_dout)
  );

endmodule  // fifo_srl_almost_full

///////////////////////////////////////////////////////////

// first-word fall-through (FWFT) FIFO using block RAM
// based on HLS generated code
module fifo_bram_almost_full #(
  parameter MEM_STYLE  = "auto",
  parameter DATA_WIDTH = 32,
  parameter ADDR_WIDTH = 5,
  parameter DEPTH      = 32,
  parameter GRACE_PERIOD = 2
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

  fifo_bram #(
    .MEM_STYLE(MEM_STYLE),
    .DATA_WIDTH(DATA_WIDTH),
    .ADDR_WIDTH(ADDR_WIDTH),
    .DEPTH(DEPTH),
    .EARLY_BACKPRESSURE(1),
    .GRACE_PERIOD(GRACE_PERIOD)
  ) storage (
    .clk(clk),
    .reset(reset),
    .if_full_n(if_full_n),
    .if_write_ce(if_write_ce),
    .if_write(if_write),
    .if_din(if_din),
    .if_empty_n(if_empty_n),
    .if_read_ce(if_read_ce),
    .if_read(if_read),
    .if_dout(if_dout)
  );

endmodule  // fifo_bram_almost_full

`default_nettype wire
