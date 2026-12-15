`default_nettype none

// A stream of frames: BANKS banks of FRAME elements in one memory, handed
// between a producer and a consumer in order. Each side is either a frame
// port (*_VIEW = 1), which acquires a bank, addresses element i of it at
// bank * FRAME + i through a one-port memory interface with read latency 1,
// and releases it, or an element stream (*_VIEW = 0), whose elements the
// channel puts into or takes from consecutive slots of each bank. Banks are
// released in the order they were acquired on each side, so a release token
// carries no data.
module frame_channel #(
  parameter DATA_WIDTH = 32,
  parameter FRAME      = 1024,
  parameter BANKS      = 2,
  parameter ADDR_WIDTH = 18,  // of a frame port's memory interface
  parameter BANK_WIDTH = 8,   // of a frame port's acquire token
  parameter W_VIEW     = 1,
  parameter R_VIEW     = 1,
  parameter MEM_STYLE  = "auto"
) (
  input wire clk,
  input wire reset,

  // producer frame port
  input  wire [ADDR_WIDTH-1:0] w_buf_address0,
  input  wire                  w_buf_ce0,
  input  wire                  w_buf_we0,
  input  wire [DATA_WIDTH-1:0] w_buf_d0,
  output wire [BANK_WIDTH-1:0] w_acquire_dout,
  output wire                  w_acquire_empty_n,
  input  wire                  w_acquire_read,
  output wire                  w_release_full_n,
  input  wire                  w_release_write,

  // producer element stream; its end-of-transmission bit (the top) is unused
  input  wire [DATA_WIDTH:0]   if_din,
  output wire                  if_full_n,
  input  wire                  if_write,

  // consumer frame port
  input  wire [ADDR_WIDTH-1:0] r_buf_address0,
  input  wire                  r_buf_ce0,
  output wire [DATA_WIDTH-1:0] r_buf_q0,
  output wire [BANK_WIDTH-1:0] r_acquire_dout,
  output wire                  r_acquire_empty_n,
  input  wire                  r_acquire_read,
  output wire                  r_release_full_n,
  input  wire                  r_release_write,

  // consumer element stream; it never carries end-of-transmission
  output wire [DATA_WIDTH:0]   if_dout,
  output wire                  if_empty_n,
  input  wire                  if_read
);

localparam DEPTH       = BANKS * FRAME;
localparam MEM_WIDTH   = DEPTH > 1 ? $clog2(DEPTH) : 1;
localparam INDEX_WIDTH = FRAME > 1 ? $clog2(FRAME) : 1;
localparam COUNT_WIDTH = $clog2(BANKS + 1);

localparam LAST_INDEX = FRAME - 1;
localparam Write = 0;
localparam Read  = 1;
localparam [1:0] VIEW = {R_VIEW != 0, W_VIEW != 0};

wire [1:0] take = {r_acquire_read, w_acquire_read};
wire [1:0] give = {r_release_write, w_release_write};
wire [1:0] ready, released, have;
wire [BANK_WIDTH-1:0] bank [1:0];
wire [MEM_WIDTH-1:0] addr [1:0];
wire can_read;
wire [1:0] step = have & {can_read, if_write};

// Each side takes its next bank in order. A release on the other side
// makes one more bank available here, free for writing or full for reading.
genvar side;
generate
  for (side = 0; side < 2; side = side + 1) begin : cursor
    // A view steps by bank at acquire, a stream by element on transfer.
    localparam Width = VIEW[side] ? BANK_WIDTH : MEM_WIDTH;
    localparam [31:0] Span = VIEW[side] ? BANKS : DEPTH;
    localparam Last = {{Width{1'b0}}, Span} - 1'b1;
    reg [Width-1:0] position;
    reg [COUNT_WIDTH-1:0] available;
    wire acquire;
    assign ready[side] = available != 0;

    always @(posedge clk) begin
      if (reset) begin
        available <= side == Write ? BANKS[COUNT_WIDTH-1:0] : 0;
        position <= 0;
      end else begin
        available <= available - {{(COUNT_WIDTH-1){1'b0}}, acquire}
                               + {{(COUNT_WIDTH-1){1'b0}}, released[1-side]};
        if (VIEW[side] ? acquire : step[side])
          position <= position == Last[Width-1:0] ? 0 : position + 1'b1;
      end
    end

    if (VIEW[side]) begin : view
      assign bank[side] = position;
      assign acquire = ready[side] & take[side];
      assign released[side] = give[side];
      assign have[side] = 1'b0;
      assign addr[side] = side == Write ? w_buf_address0[MEM_WIDTH-1:0]
                                        : r_buf_address0[MEM_WIDTH-1:0];
    end else begin : elements
      reg active;
      reg [INDEX_WIDTH-1:0] index;
      wire last = step[side] & (index == LAST_INDEX[INDEX_WIDTH-1:0]);

      assign acquire = ready[side] & (~active | last);
      assign released[side] = last;
      assign bank[side] = 0;
      assign have[side] = active;
      assign addr[side] = position;

      always @(posedge clk) begin
        if (reset) begin
          active <= 1'b0;
          index  <= 0;
        end else begin
          if (acquire) active <= 1'b1;
          else if (last) active <= 1'b0;
          if (step[side]) index <= last ? 0 : index + 1'b1;
        end
      end
    end
  end
endgenerate

assign w_acquire_dout    = bank[Write];
assign w_acquire_empty_n = VIEW[Write] & ready[Write];
assign w_release_full_n  = VIEW[Write];
assign if_full_n         = have[Write];
assign r_acquire_dout    = bank[Read];
assign r_acquire_empty_n = VIEW[Read] & ready[Read];
assign r_release_full_n  = VIEW[Read];

(* ram_style = MEM_STYLE *)
reg [DATA_WIDTH-1:0] mem[0:DEPTH-1];
reg [DATA_WIDTH-1:0] rdata;
wire wen = VIEW[Write] ? w_buf_ce0 & w_buf_we0 : step[Write];
wire ren = VIEW[Read] ? r_buf_ce0 : step[Read];

always @(posedge clk) begin
  if (wen) mem[addr[Write]] <= VIEW[Write] ? w_buf_d0 : if_din[DATA_WIDTH-1:0];
  if (ren) rdata <= mem[addr[Read]];
end

assign r_buf_q0 = VIEW[Read] ? rdata : 0;
generate
  if (VIEW[Read]) begin : consumer_view
    assign can_read = 1'b0;
    assign if_dout = 0;
    assign if_empty_n = 1'b0;
  end else begin : consumer_stream
    // Issue ahead into a two-entry buffer to sustain one element per
    // cycle despite the memory's read latency.
    reg pending;
    reg [DATA_WIDTH-1:0] head, tail;
    reg [1:0] count;
    wire pop = if_read & (count != 0);
    wire [2:0] next_count = {1'b0, count} + {2'b0, pending} - {2'b0, pop};
    assign can_read = next_count < 3'd2;
    assign if_dout = {1'b0, head};
    assign if_empty_n = count != 0;

    always @(posedge clk) begin
      if (reset) begin
        pending <= 1'b0;
        count   <= 0;
      end else begin
        pending <= step[Read];
        count   <= next_count[1:0];
      end
      if (pop) begin
        head <= count == 2'd2 ? tail : rdata;
        if (count == 2'd2) tail <= rdata;
      end else if (pending) begin
        if (count == 2'd0) head <= rdata;
        else tail <= rdata;
      end
    end
  end
endgenerate

endmodule

`default_nettype wire
