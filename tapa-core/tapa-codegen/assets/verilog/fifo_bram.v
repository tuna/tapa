`default_nettype none

// first-word fall-through (FWFT) FIFO using block RAM
// based on HLS generated code
module fifo_bram #(
  parameter MEM_STYLE  = "auto",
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

(* ram_style = MEM_STYLE *)
reg  [DATA_WIDTH-1:0] mem[0:DEPTH-1];
reg  [DATA_WIDTH-1:0] q_buf;
reg  [ADDR_WIDTH-1:0] waddr;
reg  [ADDR_WIDTH-1:0] raddr;
wire [ADDR_WIDTH-1:0] wnext;
wire [ADDR_WIDTH-1:0] rnext;
wire                  push;
wire                  pop;
reg  [ADDR_WIDTH-1:0] used;
reg                   full_n;
reg                   empty_n;
reg  [DATA_WIDTH-1:0] q_tmp;
reg                   show_ahead;
reg  [DATA_WIDTH-1:0] dout_buf;
reg                   dout_valid;

localparam DepthM1 = DEPTH[ADDR_WIDTH-1:0] - 1'd1;

// A relay must still accept the writes already in flight when it reports
// almost full. Only the upstream ready signal uses the earlier threshold.
localparam CountWidth = ADDR_WIDTH < 32 ? 32 : ADDR_WIDTH;
wire [CountWidth-1:0] occupancy = {{(CountWidth-ADDR_WIDTH){1'b0}}, used};
assign if_full_n  = EARLY_BACKPRESSURE != 0 ? ~(occupancy >= DEPTH - 1 - GRACE_PERIOD) : full_n;
assign if_empty_n = dout_valid;
assign if_dout    = dout_buf;
assign push       = full_n & if_write_ce & if_write;
assign pop        = empty_n & if_read_ce & (~dout_valid | if_read);
assign wnext      = !push              ? waddr              :
                    (waddr == DepthM1) ? {ADDR_WIDTH{1'b0}} : waddr + 1'd1;
assign rnext      = !pop               ? raddr              :
                    (raddr == DepthM1) ? {ADDR_WIDTH{1'b0}} : raddr + 1'd1;

always @(posedge clk) begin
  if (reset) begin
    waddr <= {ADDR_WIDTH{1'b0}};
    raddr <= {ADDR_WIDTH{1'b0}};
  end else begin
    waddr <= wnext;
    raddr <= rnext;
  end
end

// Simultaneous push and pop leave the RAM occupancy unchanged.
always @(posedge clk) begin
  if (reset) begin
    used <= {ADDR_WIDTH{1'b0}};
    full_n <= 1'b1;
    empty_n <= 1'b0;
  end else if (push && !pop) begin
    used <= used + 1'b1;
    full_n <= (used != DepthM1);
    empty_n <= 1'b1;
  end else if (!push && pop) begin
    used <= used - 1'b1;
    full_n <= 1'b1;
    empty_n <= (used != {{(ADDR_WIDTH-1){1'b0}},1'b1});
  end
end

// Keep the synchronous RAM read independent of forwarding so block
// RAM and UltraRAM can absorb the read register.
always @(posedge clk) begin
  if (push)
    mem[waddr] <= if_din;
  q_buf <= mem[rnext];
end

// A push into an empty RAM, or a push while taking its last word,
// supplies the next prefetch directly. A pop uses the previous prefetch.
always @(posedge clk) begin
  show_ahead <= 1'b0;
  if (reset) begin
    q_tmp <= {DATA_WIDTH{1'b0}};
    dout_buf <= {DATA_WIDTH{1'b0}};
    dout_valid <= 1'b0;
  end else begin
    if (push)
      q_tmp <= if_din;
    if (push && used == {{(ADDR_WIDTH-1){1'b0}},pop})
      show_ahead <= 1'b1;
    if (pop) begin
      dout_buf <= show_ahead ? q_tmp : q_buf;
      dout_valid <= 1'b1;
    end else if (if_read_ce & if_read) begin
      dout_valid <= 1'b0;
    end
  end
end

endmodule  // fifo_bram

`default_nettype wire
