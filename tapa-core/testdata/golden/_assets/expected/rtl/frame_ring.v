`default_nettype none

// A frame argument of the top carried by a ring of SLOTS frames in device
// memory at `base`, for a host that moves frames through memory (XRT has
// no host streams). The host and the ring hand slots over through two
// frame counters, each counting modulo 2^32 and never reset by a run: the
// host's, `host_frames`, and the ring's, `kernel_frames`. Frame f sits in
// slot f % SLOTS.
//
// INPUT = 1: the host writes frame f into its slot, then raises
// host_frames past f. The ring requests the frame in one burst request and
// writes its elements into the argument's channel (`out_*`); once the last
// one is in, it raises kernel_frames, freeing the slot.
//
// INPUT = 0: the ring reads the elements of each frame from the argument's
// channel (`in_*`). With a frame's first element there and a free slot
// (fewer than SLOTS frames written and not yet taken by the host), it
// requests the frame's write, writes the elements, and raises
// kernel_frames once memory has acknowledged them all; the host then reads
// the frame and raises host_frames past it. `drained` holds while every
// frame released into the channel (one `released` pulse each) is in
// memory: the top is done only then. With RELEASED_ELEMENTS, the channel is
// an ordinary FIFO and `released` pulses for each element written into it,
// so `drained` holds while every one of them is in memory.
//
// The ring follows host_frames only forward (by less than 2^31): XRT
// writes every argument register when it starts a run, host_frames among
// them, with the count the host set before the start, which a frame the
// host announced since has passed.
//
// Requests and data go through an async_mmap (`{count, byte address}`
// requests). A frame the kernel has not taken when a run ends stays in the
// ring for the next one, as it would in a stream.
module frame_ring #(
  parameter DATA_WIDTH = 32,    // of an element, a power of two of bytes
  parameter FRAME      = 1024,  // elements in a frame
  parameter SLOTS      = 4,
  parameter INPUT      = 1,
  parameter ADDR_WIDTH = 64,
  parameter LEN_WIDTH  = 32,    // of a request's element count
  parameter RELEASED_ELEMENTS = 0  // !INPUT: `released` counts elements
) (
  input wire clk,
  input wire rst,  // active high

  input  wire [ADDR_WIDTH-1:0] base,
  input  wire [31:0]           host_frames,
  output wire [31:0]           kernel_frames,
  output wire [63:0]           shape,  // {INPUT, SLOTS, FRAME}, for the host

  // INPUT: the elements of each frame, into the argument's channel
  output wire [DATA_WIDTH:0] out_din,
  input  wire                out_full_n,
  output wire                out_write,

  // !INPUT: the elements of each frame, from the argument's channel
  input  wire [DATA_WIDTH:0] in_dout,
  input  wire                in_empty_n,
  output wire                in_read,
  input  wire                released,
  output wire                drained,

  // the async_mmap of the ring's memory
  output wire [LEN_WIDTH+ADDR_WIDTH-1:0] read_addr_din,
  input  wire                            read_addr_full_n,
  output wire                            read_addr_write,
  input  wire [DATA_WIDTH-1:0]           read_data_dout,
  input  wire                            read_data_empty_n,
  output wire                            read_data_read,
  output wire [LEN_WIDTH+ADDR_WIDTH-1:0] write_addr_din,
  input  wire                            write_addr_full_n,
  output wire                            write_addr_write,
  output wire [DATA_WIDTH:0]             write_data_din,  // with a clear EoT bit
  input  wire                            write_data_full_n,
  output wire                            write_data_write,
  input  wire [7:0]                      write_resp_dout,
  input  wire                            write_resp_empty_n,
  output wire                            write_resp_read
);

localparam [31:0] FRAME_WORD  = FRAME;
localparam [31:0] SLOTS_WORD  = SLOTS;
localparam [31:0] WORD_BYTES  = DATA_WIDTH / 8;
localparam SIZE_WIDTH = ADDR_WIDTH > 32 ? ADDR_WIDTH : 32;
localparam [SIZE_WIDTH-1:0] FRAME_BYTES = FRAME_WORD * WORD_BYTES;
localparam [SIZE_WIDTH-1:0] LAST_SLOT = FRAME_BYTES * SLOTS_WORD - FRAME_BYTES;
// Only the ring-relative offset needs a register. The base is a full address.
localparam SLOT_BITS = $clog2({1'b0, LAST_SLOT} + 1'b1);
localparam OFFSET_WIDTH = SLOT_BITS > ADDR_WIDTH ? ADDR_WIDTH :
                          SLOT_BITS == 0 ? 1 : SLOT_BITS;
localparam [LEN_WIDTH+31:0] FRAME_LEN = {{LEN_WIDTH{1'b0}}, FRAME_WORD};
localparam INDEX_WIDTH = FRAME_WORD > 1 ? $clog2(FRAME_WORD) : 1;
// The index of a frame's last element.
localparam [INDEX_WIDTH-1:0] LAST = FRAME_WORD[INDEX_WIDTH-1:0] - 1'b1;

localparam IS_INPUT = INPUT != 0;
assign shape = {IS_INPUT, SLOTS_WORD[30:0], FRAME_WORD};

reg [OFFSET_WIDTH-1:0] offset;     // of the slot of the next frame to request
reg [INDEX_WIDTH-1:0]  index;      // of the element moving next in its frame
reg [31:0]             requested;  // frames requested from memory
reg [31:0]             frames;     // completed frames
reg [31:0]             host;       // host_frames, as it last moved forward
wire [31:0]            ahead = host_frames - host;
wire [ADDR_WIDTH-1:0] slot = {{(ADDR_WIDTH-OFFSET_WIDTH){1'b0}}, offset};
wire [LEN_WIDTH+ADDR_WIDTH-1:0] addr =
    {FRAME_LEN[LEN_WIDTH-1:0], base + slot};

wire request, move, complete;
wire last = move && index == LAST;

assign kernel_frames = frames;

always @(posedge clk) begin
  if (rst) begin
    host      <= 0;
    requested <= 0;
    offset    <= 0;
    index     <= 0;
    frames    <= 0;
  end else begin
    if (ahead != 0 && !ahead[31]) host <= host_frames;
    if (request) begin
      requested <= requested + 1'b1;
      offset    <= offset == LAST_SLOT[OFFSET_WIDTH-1:0]
                     ? 0 : offset + FRAME_BYTES[OFFSET_WIDTH-1:0];
    end
    if (move) index <= last ? 0 : index + 1'b1;
    if (complete) frames <= frames + 1'b1;
  end
end

assign read_addr_din    = IS_INPUT ? addr : 0;
assign read_addr_write  = IS_INPUT && request;
assign read_data_read   = IS_INPUT && move;
assign out_din          = IS_INPUT ? {1'b0, read_data_dout} : 0;
assign out_write        = read_data_read;

assign write_addr_din   = IS_INPUT ? 0 : addr;
assign write_addr_write = !IS_INPUT && request;
assign write_data_din   = IS_INPUT ? 0 : {1'b0, in_dout[DATA_WIDTH-1:0]};
assign write_data_write = !IS_INPUT && move;
assign write_resp_read  = IS_INPUT ? 1'b0 : write_resp_empty_n;
assign in_read          = write_data_write;

generate
  if (IS_INPUT) begin : reads
    assign request  = host != requested && read_addr_full_n;
    assign move     = read_data_empty_n && out_full_n;
    assign complete = last;
    assign drained  = 1'b1;
  end else begin : writes
    reg        open;            // the current frame has its write requested
    reg [31:0] released_count;  // frames, or elements with RELEASED_ELEMENTS
    // An acknowledgement may lag the next frame boundary by a full
    // 32-bit element count. Keep the sign of that difference separately.
    reg [32:0] acked;     // elements memory acknowledged, over all frames
    reg [32:0] frame_end; // acked once the oldest unacknowledged frame is in
    wire [32:0] lead = acked - frame_end;

    // A write request outliving its data could land in a later process's
    // memory. Wait for the first element before opening a slot.
    assign request  = !open && in_empty_n && requested - host < SLOTS_WORD &&
                      write_addr_full_n;
    assign move     = open && in_empty_n && write_data_full_n;
    assign complete = !lead[32];
    assign drained  = released_count ==
                      (RELEASED_ELEMENTS != 0 ? acked[31:0] : frames);

    always @(posedge clk) begin
      if (rst) begin
        open           <= 1'b0;
        released_count <= 0;
        acked          <= 0;
        frame_end      <= {1'b0, FRAME_WORD};
      end else begin
        if (request) open <= 1'b1;
        else if (last) open <= 1'b0;
        if (released) released_count <= released_count + 1'b1;
        if (write_resp_empty_n) acked <= acked + {25'd0, write_resp_dout} + 1'b1;
        // One frame a cycle: a response may complete several small ones.
        if (complete) frame_end <= frame_end + {1'b0, FRAME_WORD};
      end
    end
  end
endgenerate

endmodule

`default_nettype wire
