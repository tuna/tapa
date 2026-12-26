`default_nettype none

// first-word fall-through (FWFT) FIFO
module fifo #(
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

// All storage choices expose the same FIFO handshakes. Only the
// forwarding register omits the queue depth and backpressure settings.
`define TAPA_FIFO_PINS \
    .clk(clk), .reset(reset), \
    .if_full_n(if_full_n), .if_write_ce(if_write_ce), \
    .if_write(if_write), .if_din(if_din), \
    .if_empty_n(if_empty_n), .if_read_ce(if_read_ce), \
    .if_read(if_read), .if_dout(if_dout)
`define TAPA_FIFO_STORAGE \
    .DATA_WIDTH(DATA_WIDTH), .ADDR_WIDTH(ADDR_WIDTH), .DEPTH(DEPTH), \
    .EARLY_BACKPRESSURE(EARLY_BACKPRESSURE), .GRACE_PERIOD(GRACE_PERIOD)

generate
  if (DEPTH == 1 && EARLY_BACKPRESSURE == 0) begin : d1
    fifo_fwd #(.DATA_WIDTH(DATA_WIDTH)) unit (`TAPA_FIFO_PINS);
  end else if (DEPTH >= 128) begin : ram
    localparam Style = DATA_WIDTH >= 36 && DEPTH >= 4096 ? "ultra" : "block";
    fifo_bram #(
      .MEM_STYLE(Style), `TAPA_FIFO_STORAGE
    ) unit (`TAPA_FIFO_PINS);
  end else begin : srl
    fifo_srl #(`TAPA_FIFO_STORAGE) unit (`TAPA_FIFO_PINS);
  end
endgenerate

endmodule  // fifo

`undef TAPA_FIFO_PINS
`undef TAPA_FIFO_STORAGE

`default_nettype wire
