`default_nettype none

module async_mmap #(
  parameter BufferSize        = 32,
  parameter BufferSizeLog     = 5,
  parameter AddrWidth         = 64,
  parameter AxiSideAddrWidth  = 64,
  parameter DataWidth         = 512,
  parameter DataWidthBytesLog = 6,  // must equal log2(DataWidth/8)
  parameter WaitTimeWidth     = 4,
  parameter BurstLenWidth     = 8,
  // bits of the element count in an address request ({count, address});
  // 0: an address request is one element's address
  parameter ReqLenWidth       = 0,
  // implement the FIFOs for the read channel
  // if set to 0: disconnect the data link
  parameter EnableReadChannel = 1,
  parameter EnableWriteChannel= 1,
  // for burst inference
  parameter MaxWaitTime       = 3,
  parameter MaxBurstLen       = 15
) (
  // pragma RS clk port=clk
  // pragma RS rst port=rst active=high
  input wire clk,
  input wire rst, // active high

  // axi write addr channel
  // pragma RS handshake valid=m_axi_AWVALID ready=m_axi_AWREADY data=m_axi_AW.*
  output wire                        m_axi_AWVALID,
  input  wire                        m_axi_AWREADY,
  output wire [AxiSideAddrWidth-1:0] m_axi_AWADDR,
  output wire [0:0]                  m_axi_AWID,
  output wire [7:0]                  m_axi_AWLEN,
  output wire [2:0]                  m_axi_AWSIZE,
  output wire [1:0]                  m_axi_AWBURST,
  output wire [0:0]                  m_axi_AWLOCK,
  output wire [3:0]                  m_axi_AWCACHE,
  output wire [2:0]                  m_axi_AWPROT,
  output wire [3:0]                  m_axi_AWQOS,

  // axi write data channel
  // pragma RS handshake valid=m_axi_WVALID ready=m_axi_WREADY data=m_axi_W.*
  output wire                   m_axi_WVALID,
  input  wire                   m_axi_WREADY,
  output wire [DataWidth-1:0]   m_axi_WDATA,
  output wire [DataWidth/8-1:0] m_axi_WSTRB,
  output wire                   m_axi_WLAST,

  // axi write acknowledge channel
  // pragma RS handshake valid=m_axi_BVALID ready=m_axi_BREADY data=m_axi_B.*
  input  wire       m_axi_BVALID,
  output wire       m_axi_BREADY,
  input  wire [1:0] m_axi_BRESP,
  input  wire [0:0] m_axi_BID,

  // axi read addr channel
  // pragma RS handshake valid=m_axi_ARVALID ready=m_axi_ARREADY data=m_axi_AR.*
  output wire                        m_axi_ARVALID,
  input  wire                        m_axi_ARREADY,
  output wire [AxiSideAddrWidth-1:0] m_axi_ARADDR,
  output wire [0:0]                  m_axi_ARID,
  output wire [7:0]                  m_axi_ARLEN,
  output wire [2:0]                  m_axi_ARSIZE,
  output wire [1:0]                  m_axi_ARBURST,
  output wire [0:0]                  m_axi_ARLOCK,
  output wire [3:0]                  m_axi_ARCACHE,
  output wire [2:0]                  m_axi_ARPROT,
  output wire [3:0]                  m_axi_ARQOS,

  // axi read response channel
  // pragma RS handshake valid=m_axi_RVALID ready=m_axi_RREADY data=m_axi_R.*
  input  wire                 m_axi_RVALID,
  output wire                 m_axi_RREADY,
  input  wire [DataWidth-1:0] m_axi_RDATA,
  input  wire                 m_axi_RLAST,
  input  wire [0:0]           m_axi_RID,
  input  wire [1:0]           m_axi_RRESP,


  // push read addr here
  // pragma RS handshake valid=read_addr_write ready=read_addr_full_n data=read_addr_din
  input  wire [ReqLenWidth+AddrWidth-1:0] read_addr_din,
  input  wire                 read_addr_write,
  output wire                 read_addr_full_n,

  // pop read resp here
  // pragma RS handshake valid=read_data_empty_n ready=read_data_read data=read_data_dout
  output wire [DataWidth-1:0] read_data_dout,
  input  wire                 read_data_read,
  output wire                 read_data_empty_n,

  // push write addr and data here
  // pragma RS handshake valid=write_addr_write ready=write_addr_full_n data=write_addr_din
  // pragma RS handshake valid=write_data_write ready=write_data_full_n data=write_data_din
  input  wire [ReqLenWidth+AddrWidth-1:0] write_addr_din,
  input  wire                 write_addr_write,
  output wire                 write_addr_full_n,
  input  wire [DataWidth-1:0] write_data_din,
  input  wire                 write_data_write,
  output wire                 write_data_full_n,

  // pop write resp here
  // pragma RS handshake valid=write_resp_empty_n ready=write_resp_read data=write_resp_dout
  output wire [7:0] write_resp_dout,
  input  wire       write_resp_read,
  output wire       write_resp_empty_n
);

  // A user that pushes each write address with its data stops pushing
  // addresses when the write data buffer is full. The buffer holds a whole
  // burst besides its own depth, so it fills only behind data of bursts
  // already sent to the AXI write channel; the burst detector waits while
  // it is full and that data has a beat to send, instead of closing a short
  // burst on its timeout.
  localparam WriteDataDepth = BufferSize + MaxBurstLen + 1;

  // Bursts holding a burst request: up to 2^BurstLenWidth beats or 4 KB.
  localparam PageBeats = 4096 >> DataWidthBytesLog;
  localparam MaxRequestBurstLen =
      (PageBeats < (1 << BurstLenWidth) ? PageBeats : (1 << BurstLenWidth)) - 1;

  wire  [BurstLenWidth-1:0] burst_write_len_din;
  wire                      burst_write_len_full_n;
  wire                      burst_write_len_write;
  wire  [BurstLenWidth-1:0] burst_write_len_dout;
  wire                      burst_write_len_empty_n;
  wire                      burst_write_len_read;

  wire [BurstLenWidth-1:0] write_req_din;
  wire                     write_req_write;
  wire                     write_req_full_n;
  wire [BurstLenWidth-1:0] write_req_dout;
  wire                     write_req_read;
  wire                     write_req_empty_n;

  wire burst_write_last_din;
  wire burst_write_last_full_n;
  wire burst_write_last_write;
  wire burst_write_last_dout;
  wire burst_write_last_empty_n;

  // Read and write addresses pass through identical request, split,
  // merge and AXI queues. Only writes also need the length for WLAST
  // and for counting completed beats on the response channel.
  genvar side;
  generate
    for (side = 0; side < 2; side = side + 1) begin : address
      localparam IsWrite = side == 1;
      localparam Enabled = IsWrite ? EnableWriteChannel : EnableReadChannel;

      wire request_full_n, request_empty_n, request_read;
      wire [ReqLenWidth+AddrWidth-1:0] request;

      relay_station #(
        .DATA_WIDTH(ReqLenWidth + AddrWidth),
        .ADDR_WIDTH(BufferSizeLog),
        .DEPTH     (BufferSize),
        .LEVEL     (1),
        .CONNECT   (Enabled)
      ) requests (
        .clk(clk),
        .reset(rst),
        .if_full_n  (request_full_n),
        .if_write_ce(1'b1),
        .if_write   (IsWrite ? write_addr_write : read_addr_write),
        .if_din     (IsWrite ? write_addr_din : read_addr_din),
        .if_empty_n (request_empty_n),
        .if_read_ce (1'b1),
        .if_read    (request_read),
        .if_dout    (request)
      );

      wire [BurstLenWidth+AddrWidth-1:0] piece;
      wire piece_empty_n, piece_read;
      if (ReqLenWidth == 0) begin : element
        assign piece = {{BurstLenWidth{1'b0}}, request};
        assign piece_empty_n = request_empty_n;
        assign request_read = piece_read;
      end else begin : burst
        burst_split #(
          .AddrWidth        (AddrWidth),
          .LenWidth         (ReqLenWidth),
          .DataWidthBytesLog(DataWidthBytesLog),
          .BurstLenWidth    (BurstLenWidth),
          .MaxBurstLen      (MaxRequestBurstLen)
        ) split (
          .clk(clk),
          .rst(rst),
          .req_dout    (request),
          .req_empty_n (request_empty_n),
          .req_read    (request_read),
          .addr_dout   (piece),
          .addr_empty_n(piece_empty_n),
          .addr_read   (piece_read)
        );
      end

      wire [BurstLenWidth+AddrWidth-1:0] merged;
      wire merged_full_n, merged_write;
      wire [BurstLenWidth-1:0] data_len, response_len;
      wire data_len_write, response_len_write;

      detect_burst #(
        .AddrWidth        (AddrWidth),
        .DataWidthBytesLog(DataWidthBytesLog),
        .WaitTimeWidth    (WaitTimeWidth),
        .BurstLenWidth    (BurstLenWidth)
      ) detect (
        .clk(clk),
        .rst(rst),
        .max_wait_time        (MaxWaitTime[WaitTimeWidth-1:0]),
        .max_burst_len        (MaxBurstLen[BurstLenWidth-1:0]),
        .max_request_burst_len(MaxRequestBurstLen[BurstLenWidth-1:0]),
        .hold(IsWrite && !write_data_full_n && burst_write_last_empty_n),
        .addr_dout   (piece),
        .addr_empty_n(piece_empty_n),
        .addr_read   (piece_read),
        .addr_din    (merged),
        .addr_full_n (merged_full_n),
        .addr_write  (merged_write),
        .burst_len_0_din   (data_len),
        .burst_len_0_full_n(IsWrite ? burst_write_len_full_n : 1'b1),
        .burst_len_0_write (data_len_write),
        .burst_len_1_din   (response_len),
        .burst_len_1_full_n(IsWrite ? write_req_full_n : 1'b1),
        .burst_len_1_write (response_len_write)
      );

      wire [AddrWidth-1:0] addr;
      wire [BurstLenWidth-1:0] len;
      wire valid;

      relay_station #(
        .DATA_WIDTH(BurstLenWidth + AddrWidth),
        .ADDR_WIDTH(BufferSizeLog),
        .DEPTH     (BufferSize),
        .LEVEL     (1),
        .CONNECT   (Enabled)
      ) bursts (
        .clk(clk),
        .reset(rst),
        .if_full_n  (merged_full_n),
        .if_write_ce(1'b1),
        .if_write   (merged_write),
        .if_din     (merged),
        .if_empty_n (valid),
        .if_read_ce (1'b1),
        .if_read    (IsWrite ? m_axi_AWREADY : m_axi_ARREADY),
        .if_dout    ({len, addr})
      );

      wire [AxiSideAddrWidth-1:0] extended = {{(AxiSideAddrWidth - AddrWidth){1'b0}}, addr};
      if (IsWrite) begin : write
        assign write_addr_full_n = request_full_n;
        assign m_axi_AWVALID = valid;
        assign m_axi_AWADDR = extended;
        assign m_axi_AWLEN = len;
        assign burst_write_len_din = data_len;
        assign burst_write_len_write = data_len_write;
        assign write_req_din = response_len;
        assign write_req_write = response_len_write;
      end else begin : read
        assign read_addr_full_n = request_full_n;
        assign m_axi_ARVALID = valid;
        assign m_axi_ARADDR = extended;
        assign m_axi_ARLEN = len;
      end
    end
  endgenerate

  relay_station #(
    .DATA_WIDTH(BurstLenWidth),
    .ADDR_WIDTH(BufferSizeLog),
    .DEPTH     (BufferSize),
    .LEVEL     (1),
    .CONNECT   (EnableWriteChannel)
  ) burst_write_len (
    .clk  (clk),
    .reset(rst),

    // from burst detector
    .if_full_n  (burst_write_len_full_n),
    .if_write_ce(1'b1),
    .if_write   (burst_write_len_write),
    .if_din     (burst_write_len_din),

    // to last generator
    .if_empty_n(burst_write_len_empty_n),
    .if_read_ce(1'b1),
    .if_read   (burst_write_len_read),
    .if_dout   (burst_write_len_dout)
  );

  // generate last signal for W channel
  generate_last #(
    .BurstLenWidth(BurstLenWidth)
  ) generate_last_unit(
    .clk(clk),
    .rst(rst),

    .burst_len_dout   (burst_write_len_dout),
    .burst_len_empty_n(burst_write_len_empty_n),
    .burst_len_read   (burst_write_len_read),

    .last_din   (burst_write_last_din),
    .last_full_n(burst_write_last_full_n),
    .last_write (burst_write_last_write)
  );

  // write req buffer that remembers the burst length of each write transaction
  relay_station #(
    .DATA_WIDTH(BurstLenWidth),
    .ADDR_WIDTH(BufferSizeLog),
    .DEPTH     (BufferSize),
    .LEVEL     (1),
    .CONNECT   (EnableWriteChannel)
  ) write_req (
    .clk  (clk),
    .reset(rst),

    // from burst detector
    .if_full_n  (write_req_full_n),
    .if_write_ce(1'b1),
    .if_write   (write_req_write),
    .if_din     (write_req_din),

    // to write resp buffer
    .if_empty_n(write_req_empty_n),
    .if_read_ce(1'b1),
    .if_read   (write_req_read),
    .if_dout   (write_req_dout)
  );

  // write data buffer
  wire [DataWidth-1:0] write_data_dout;
  wire                 write_data_empty_n;
  relay_station #(
    .DATA_WIDTH(DataWidth),
    .ADDR_WIDTH($clog2(WriteDataDepth)),
    .DEPTH     (WriteDataDepth),
    .LEVEL     (1),
    .CONNECT   (EnableWriteChannel)
  ) write_data (
    .clk  (clk),
    .reset(rst),

    // from user
    .if_full_n  (write_data_full_n),
    .if_write_ce(1'b1),
    .if_write   (write_data_write),
    .if_din     (write_data_din),

    // to axi
    .if_empty_n(write_data_empty_n),
    .if_read_ce(1'b1),
    // deal with when data-relay_station is non empty but last-relay_station is empty
    .if_read   (m_axi_WREADY && burst_write_last_empty_n),
    .if_dout   (write_data_dout)
  );

  // this relay_station should be synchronized with the wr_data relay_station
  relay_station #(
    .DATA_WIDTH(1),
    .ADDR_WIDTH(BufferSizeLog),
    .DEPTH     (BufferSize),
    .LEVEL     (1),
    .CONNECT   (EnableWriteChannel)
  ) burst_write_last (
    .clk  (clk),
    .reset(rst),

    // from burst detector
    .if_full_n  (burst_write_last_full_n),
    .if_write_ce(1'b1),
    .if_write   (burst_write_last_write),
    .if_din     (burst_write_last_din),

    // to axi
    .if_empty_n(burst_write_last_empty_n),
    .if_read_ce(1'b1),
    // deal with when last-relay_station is non-empty while data-relay_station is empty
    .if_read   (m_axi_WREADY && write_data_empty_n),
    .if_dout   (burst_write_last_dout)
  );

  // write resp buffer
  wire [BurstLenWidth-1:0] write_resp_din   = write_req_dout;
  wire                     write_resp_write = m_axi_BVALID && write_req_empty_n;
  wire                     write_resp_full_n;
  relay_station #(
    .DATA_WIDTH(BurstLenWidth),
    .ADDR_WIDTH(BufferSizeLog),
    .DEPTH     (BufferSize),
    .LEVEL     (1),
    .CONNECT   (EnableWriteChannel)
  ) write_resp (
    .clk  (clk),
    .reset(rst),

    // from write req buffer and axi
    .if_full_n  (write_resp_full_n),
    .if_write_ce(1'b1),
    .if_write   (write_resp_write),
    .if_din     (write_resp_din),

    // to user
    .if_empty_n(write_resp_empty_n),
    .if_read_ce(1'b1),
    .if_read   (write_resp_read),
    .if_dout   (write_resp_dout)
  );

  // AW channel
  assign m_axi_AWID     = 0;
  assign m_axi_AWSIZE   = DataWidthBytesLog;
  assign m_axi_AWBURST  = 1;        // INCR mode
  assign m_axi_AWLOCK   = 0;        // Xilinx only supports 0
  assign m_axi_AWCACHE  = 4'b0011;  // Xilinx only supports 4'b0011
  assign m_axi_AWPROT   = 0;
  assign m_axi_AWQOS    = 0;

  // W channel
  assign m_axi_WVALID = write_data_empty_n && burst_write_last_empty_n;
  assign m_axi_WDATA  = write_data_dout;
  assign m_axi_WSTRB  = {(DataWidth/8){1'b1}};  // assume every bit is valid
  assign m_axi_WLAST  = burst_write_last_dout;

  // B channel
  assign m_axi_BREADY   = write_resp_full_n && write_req_empty_n;
  assign write_req_read = write_resp_full_n && m_axi_BVALID;

  // read resp buffer
  wire [DataWidth-1:0] read_data_din;
  wire                 read_data_write;
  wire                 read_data_full_n;
  relay_station #(
    .DATA_WIDTH(DataWidth),
    .ADDR_WIDTH(BufferSizeLog),
    .DEPTH     (BufferSize),
    .LEVEL     (1),
    .CONNECT   (EnableReadChannel)
  ) read_data (
    .clk  (clk),
    .reset(rst),

    // from axi
    .if_full_n  (read_data_full_n),
    .if_write_ce(1'b1),
    .if_write   (read_data_write),
    .if_din     (read_data_din),

    // to user
    .if_empty_n(read_data_empty_n),
    .if_read_ce(1'b1),
    .if_read   (read_data_read),
    .if_dout   (read_data_dout)
  );

  // AR channel
  assign m_axi_ARID           = 0;
  assign m_axi_ARSIZE         = DataWidthBytesLog;
  assign m_axi_ARBURST        = 1;        // INCR mode
  assign m_axi_ARLOCK         = 0;        // Xilinx only supports 0
  assign m_axi_ARCACHE        = 4'b0011;  // Xilinx only supports 4'b0011
  assign m_axi_ARPROT         = 0;
  assign m_axi_ARQOS          = 0;

  // R channel
  assign m_axi_RREADY    = read_data_full_n;
  assign read_data_write = m_axi_RVALID;
  assign read_data_din   = m_axi_RDATA;

  // unused input signals
  wire _unused = &{1'b0,
    m_axi_BRESP,
    m_axi_BID,
    m_axi_RLAST,
    m_axi_RID,
    m_axi_RRESP,
    1'b0};

endmodule  // async_mmap

`default_nettype wire
