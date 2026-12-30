`default_nettype none

// first-word fall-through (FWFT) FIFO using block RAM
// based on HLS generated code
module fifo_bram #(
  parameter MEM_STYLE = "auto",
  parameter DATA_WIDTH = 32, ADDR_WIDTH = 5, DEPTH = 32,
  parameter EARLY_BACKPRESSURE = 0, GRACE_PERIOD = 0
) (
  input wire clk, reset,

  // write
  output wire                  if_full_n,
  input  wire                  if_write_ce, if_write,
  input  wire [DATA_WIDTH-1:0] if_din,

  // read
  output wire                  if_empty_n,
  input  wire                  if_read_ce, if_read,
  output wire [DATA_WIDTH-1:0] if_dout
);

(* ram_style = MEM_STYLE *)
reg [DATA_WIDTH-1:0] mem[0:DEPTH-1];
reg [ADDR_WIDTH-1:0] waddr, raddr, used;
reg full_n, empty_n;
reg [DATA_WIDTH-1:0] dout_buf;
reg dout_valid;

localparam [ADDR_WIDTH-1:0] DepthM1 = DEPTH[ADDR_WIDTH-1:0] - 1'd1;

// A relay must still accept the writes already in flight when it reports
// almost full. Only the upstream ready signal uses the earlier threshold.
localparam CountWidth = ADDR_WIDTH < 32 ? 32 : ADDR_WIDTH;
wire [CountWidth-1:0] occupancy = {{(CountWidth-ADDR_WIDTH){1'b0}}, used};
assign if_full_n  = EARLY_BACKPRESSURE != 0 ? ~(occupancy >= DEPTH - 1 - GRACE_PERIOD) : full_n;
assign if_empty_n = dout_valid;
assign if_dout    = dout_buf;

function [ADDR_WIDTH-1:0] next_addr(input [ADDR_WIDTH-1:0] addr, input enable);
  next_addr = !enable ? addr : (addr == DepthM1 ? 0 : addr + 1'b1);
endfunction

wire push = full_n & if_write_ce & if_write;
wire advance = if_read_ce & (~dout_valid | if_read);
wire pop = empty_n & advance;
wire [ADDR_WIDTH-1:0] rnext = next_addr(raddr, pop);

// Forward a push into empty RAM or one concurrent with taking its
// last word. Keep the synchronous read separate so block RAM and
// UltraRAM can absorb its register.
reg [DATA_WIDTH-1:0] q_buf, q_tmp;
reg show_ahead;
always @(posedge clk) begin
  show_ahead <= 1'b0;
  if (push) begin
    mem[waddr] <= if_din;
    q_tmp <= if_din;
    if (used == {{(ADDR_WIDTH-1){1'b0}},pop}) show_ahead <= 1'b1;
  end
  q_buf <= mem[rnext];
end

// A push and pop together leave both occupancy and RAM flags unchanged.
always @(posedge clk) begin
  if (reset) begin
    waddr <= 0;
    raddr <= 0;
    used <= 0;
    full_n <= 1'b1;
    empty_n <= 1'b0;
    dout_buf <= 0;
    dout_valid <= 1'b0;
  end else begin
    waddr <= next_addr(waddr, push);
    raddr <= rnext;
    if (push && !pop) begin
      used <= used + 1'b1;
      full_n <= used != DepthM1;
      empty_n <= 1'b1;
    end else if (!push && pop) begin
      used <= used - 1'b1;
      full_n <= 1'b1;
      empty_n <= used != 1;
    end
    if (advance) dout_valid <= empty_n;
    if (pop) dout_buf <= show_ahead ? q_tmp : q_buf;
  end
end

endmodule  // fifo_bram

`default_nettype wire
