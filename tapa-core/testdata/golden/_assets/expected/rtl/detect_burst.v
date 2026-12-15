`default_nettype none

// Detect bursts from a stream of `{beats - 1, address}` pieces: merge
// consecutive pieces into AXI bursts. A piece of one element is an element
// request; a longer one is a piece of a burst request. A burst of element
// requests only is at most max_burst_len + 1 beats, and waits up to
// max_wait_time cycles for its next element. A burst holding a piece of a
// burst request is at most max_request_burst_len + 1 beats, and goes out
// the first cycle no contiguous piece is there to extend it.
module detect_burst #(
  parameter AddrWidth         = 64,
  parameter DataWidthBytesLog = 6,
  parameter WaitTimeWidth     = 4,
  parameter BurstLenWidth     = 8
) (
  input wire clk,
  input wire rst,

  input wire [WaitTimeWidth-1:0] max_wait_time,
  input wire [BurstLenWidth-1:0] max_burst_len,  // 0 disables element-only merging
  input wire [BurstLenWidth-1:0] max_request_burst_len,
  // Pause the element timeout while the producer waits for write data
  // space. A burst request still goes out on the first gap.
  input wire                     hold,

  input  wire [BurstLenWidth+AddrWidth-1:0] addr_dout,
  input  wire                               addr_empty_n,
  output wire                               addr_read,

  output wire [BurstLenWidth+AddrWidth-1:0] addr_din,
  input  wire                               addr_full_n,
  output wire                               addr_write,

  output wire [BurstLenWidth-1:0] burst_len_0_din,
  input  wire                     burst_len_0_full_n,
  output wire                     burst_len_0_write,

  output wire [BurstLenWidth-1:0] burst_len_1_din,
  input  wire                     burst_len_1_full_n,
  output wire                     burst_len_1_write
);
  localparam NextAddrWidth = AddrWidth - DataWidthBytesLog;

  // All three outputs advance together. Backpressure also freezes the
  // registered input and the timeout of the open burst.
  wire ready = addr_full_n && burst_len_0_full_n && burst_len_1_full_n;
  assign addr_read = ready && addr_empty_n;

  reg                     piece_valid;
  reg [AddrWidth-1:0]     piece_addr;
  reg [BurstLenWidth-1:0] piece_len;

  reg                     base_valid;
  reg [AddrWidth-1:0]     base_addr;
  reg [NextAddrWidth-1:0] next_addr;
  reg [BurstLenWidth-1:0] burst_len;
  reg                     eager;  // includes a multi-beat piece
  reg [WaitTimeWidth-1:0] wait_time;

  // The extra bit detects length overflow. Even adjacent pieces must
  // start separate AXI bursts at a 4 KB boundary.
  wire [NextAddrWidth-1:0] beat = piece_addr[AddrWidth-1:DataWidthBytesLog];
  wire [BurstLenWidth:0] merged_len = burst_len + piece_len + 1'b1;
  wire merged_eager = eager || piece_len != 0;
  wire fits = merged_eager ? merged_len <= {1'b0, max_request_burst_len}
                           : burst_len < max_burst_len;
  wire merge = base_valid && beat == next_addr && piece_addr[11:0] != 0 && fits;
  wire expire = eager || (!hold && wait_time >= max_wait_time);

  assign addr_write = ready && base_valid && (piece_valid ? !merge : expire);
  assign burst_len_0_write = addr_write;
  assign burst_len_1_write = addr_write;
  assign addr_din = {burst_len, base_addr};
  assign burst_len_0_din = burst_len;
  assign burst_len_1_din = burst_len;

  always @(posedge clk) begin
    if (rst) begin
      // The upstream FIFO may still present its old head on the reset edge.
      piece_valid <= 1'b0;
      base_valid <= 1'b0;
      base_addr <= 0;
      next_addr <= 1;
      burst_len <= 0;
      eager <= 1'b0;
      wait_time <= 0;
    end else if (ready) begin
      piece_valid <= addr_empty_n;
      {piece_len, piece_addr} <= addr_dout;

      if (piece_valid) begin
        // A new burst may start on the edge that emits the previous one.
        // Either way, the next address follows this piece.
        base_valid <= 1'b1;
        next_addr <= beat +
                     {{(NextAddrWidth-BurstLenWidth){1'b0}}, piece_len} + 1'b1;
        wait_time <= 0;
        if (merge) begin
          burst_len <= merged_len[BurstLenWidth-1:0];
          eager <= merged_eager;
        end else begin
          base_addr <= piece_addr;
          burst_len <= piece_len;
          eager <= piece_len != 0;
        end
      end else if (base_valid && expire) begin
        base_valid <= 1'b0;
        burst_len <= 0;
        eager <= 1'b0;
        wait_time <= 0;
      end else if (base_valid && !hold) begin
        wait_time <= wait_time + 1'b1;
      end
    end
  end

endmodule  // detect_burst

`default_nettype wire
