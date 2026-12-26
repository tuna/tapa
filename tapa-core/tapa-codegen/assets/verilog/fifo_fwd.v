`default_nettype none

// first-word fall-through (FWFT) FIFO with latency=0 and depth=1
module fifo_fwd #(
  parameter MEM_STYLE  = "",  // ignored
  parameter DATA_WIDTH = 32,
  parameter ADDR_WIDTH = 0,   // ignored
  parameter DEPTH      = 1    // ignored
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
  reg [DATA_WIDTH-1:0] mem;
  reg                  is_mem_valid;

  wire read, write;
  assign read  = if_read && if_read_ce;
  assign write = if_write && if_write_ce;

  // An empty FIFO can forward the new word directly to the reader.
  assign if_empty_n = is_mem_valid || write;
  assign if_full_n  = !is_mem_valid;
  assign if_dout    = is_mem_valid ? mem : if_din;

  always @(posedge clk) begin
    if (reset)
      is_mem_valid <= 1'b0;
    else begin
      if (is_mem_valid) begin
        if (read) is_mem_valid <= 1'b0;
      end else if (write && !read)
        is_mem_valid <= 1'b1;
      if (write && if_full_n)
        mem <= if_din;
    end
  end

endmodule  // fifo_fwd

`default_nettype wire
