module Drain (
  input wire ap_clk,
  input wire ap_rst_n,
  input wire ap_start,
  output wire ap_done,
  output wire ap_idle,
  output wire ap_ready,
  input wire [32:0] turned_s_dout,
  input wire turned_s_empty_n,
  output wire turned_s_read,
  input wire [32:0] turned_peek_dout,
  input wire turned_peek_empty_n,
  output wire turned_peek_read,
  input wire [63:0] dst_offset,
  input wire [31:0] n,
  output wire [63:0] m_axi_dst_ARADDR,
  output wire [1:0] m_axi_dst_ARBURST,
  output wire [3:0] m_axi_dst_ARCACHE,
  output wire m_axi_dst_ARID,
  output wire [7:0] m_axi_dst_ARLEN,
  output wire m_axi_dst_ARLOCK,
  output wire [2:0] m_axi_dst_ARPROT,
  output wire [3:0] m_axi_dst_ARQOS,
  input wire m_axi_dst_ARREADY,
  output wire [2:0] m_axi_dst_ARSIZE,
  output wire m_axi_dst_ARVALID,
  output wire [63:0] m_axi_dst_AWADDR,
  output wire [1:0] m_axi_dst_AWBURST,
  output wire [3:0] m_axi_dst_AWCACHE,
  output wire m_axi_dst_AWID,
  output wire [7:0] m_axi_dst_AWLEN,
  output wire m_axi_dst_AWLOCK,
  output wire [2:0] m_axi_dst_AWPROT,
  output wire [3:0] m_axi_dst_AWQOS,
  input wire m_axi_dst_AWREADY,
  output wire [2:0] m_axi_dst_AWSIZE,
  output wire m_axi_dst_AWVALID,
  input wire m_axi_dst_BID,
  output wire m_axi_dst_BREADY,
  input wire [1:0] m_axi_dst_BRESP,
  input wire m_axi_dst_BVALID,
  input wire [31:0] m_axi_dst_RDATA,
  input wire m_axi_dst_RID,
  input wire m_axi_dst_RLAST,
  output wire m_axi_dst_RREADY,
  input wire [1:0] m_axi_dst_RRESP,
  input wire m_axi_dst_RVALID,
  output wire [31:0] m_axi_dst_WDATA,
  output wire m_axi_dst_WLAST,
  input wire m_axi_dst_WREADY,
  output wire [3:0] m_axi_dst_WSTRB,
  output wire m_axi_dst_WVALID
);

wire ap_rst;
wire __tapa_i0_ap_start;
wire __tapa_i0_ap_ready;
wire __tapa_i0_ap_done;
wire __tapa_i0_ap_idle;
wire __tapa_i0_is_done;
wire [63:0] __tapa_i0_dst_offset;
wire [31:0] __tapa_i0_n_arg;
wire __tapa_i1_ap_start;
wire __tapa_i1_ap_ready;
wire __tapa_i1_ap_done;
wire __tapa_i1_ap_idle;
wire __tapa_i1_is_done;
wire [31:0] __tapa_i1_n_arg;
wire [17:0] __tapa_q0_w_buf_address0;
wire __tapa_q0_w_buf_ce0;
wire __tapa_q0_w_buf_we0;
wire [31:0] __tapa_q0_w_buf_d0;
wire [7:0] __tapa_q0_w_acquire_dout;
wire __tapa_q0_w_acquire_empty_n;
wire __tapa_q0_w_acquire_read;
wire __tapa_q0_w_release_din;
wire __tapa_q0_w_release_full_n;
wire __tapa_q0_w_release_write;
wire [32:0] __tapa_q0_dout;
wire __tapa_q0_empty_n;
wire __tapa_q0_read;

Store Store_0 (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(__tapa_i0_ap_start),
  .ap_done(__tapa_i0_ap_done),
  .ap_idle(__tapa_i0_ap_idle),
  .ap_ready(__tapa_i0_ap_ready),
  .dst_r(__tapa_i0_dst_offset),
  .m_axi_dst_ARADDR(m_axi_dst_ARADDR),
  .m_axi_dst_ARBURST(m_axi_dst_ARBURST),
  .m_axi_dst_ARID(m_axi_dst_ARID),
  .m_axi_dst_ARLEN(m_axi_dst_ARLEN),
  .m_axi_dst_ARREADY(m_axi_dst_ARREADY),
  .m_axi_dst_ARSIZE(m_axi_dst_ARSIZE),
  .m_axi_dst_ARVALID(m_axi_dst_ARVALID),
  .m_axi_dst_AWADDR(m_axi_dst_AWADDR),
  .m_axi_dst_AWBURST(m_axi_dst_AWBURST),
  .m_axi_dst_AWID(m_axi_dst_AWID),
  .m_axi_dst_AWLEN(m_axi_dst_AWLEN),
  .m_axi_dst_AWREADY(m_axi_dst_AWREADY),
  .m_axi_dst_AWSIZE(m_axi_dst_AWSIZE),
  .m_axi_dst_AWVALID(m_axi_dst_AWVALID),
  .m_axi_dst_BID(m_axi_dst_BID),
  .m_axi_dst_BREADY(m_axi_dst_BREADY),
  .m_axi_dst_BRESP(m_axi_dst_BRESP),
  .m_axi_dst_BVALID(m_axi_dst_BVALID),
  .m_axi_dst_RDATA(m_axi_dst_RDATA),
  .m_axi_dst_RID(m_axi_dst_RID),
  .m_axi_dst_RLAST(m_axi_dst_RLAST),
  .m_axi_dst_RREADY(m_axi_dst_RREADY),
  .m_axi_dst_RRESP(m_axi_dst_RRESP),
  .m_axi_dst_RVALID(m_axi_dst_RVALID),
  .m_axi_dst_WDATA(m_axi_dst_WDATA),
  .m_axi_dst_WLAST(m_axi_dst_WLAST),
  .m_axi_dst_WREADY(m_axi_dst_WREADY),
  .m_axi_dst_WSTRB(m_axi_dst_WSTRB),
  .m_axi_dst_WVALID(m_axi_dst_WVALID),
  .in_s_dout(__tapa_q0_dout),
  .in_peek_dout(__tapa_q0_dout),
  .in_s_empty_n(__tapa_q0_empty_n),
  .in_peek_empty_n(__tapa_q0_empty_n),
  .in_s_read(__tapa_q0_read),
  .n(__tapa_i0_n_arg)
);

TurnIn TurnIn_0 (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(__tapa_i1_ap_start),
  .ap_done(__tapa_i1_ap_done),
  .ap_idle(__tapa_i1_ap_idle),
  .ap_ready(__tapa_i1_ap_ready),
  .in_s_dout(turned_s_dout),
  .in_peek_dout(turned_peek_dout),
  .in_s_empty_n(turned_s_empty_n),
  .in_peek_empty_n(turned_peek_empty_n),
  .in_s_read(turned_s_read),
  .n(__tapa_i1_n_arg),
  .out_buf_address0(__tapa_q0_w_buf_address0),
  .out_buf_ce0(__tapa_q0_w_buf_ce0),
  .out_buf_we0(__tapa_q0_w_buf_we0),
  .out_buf_d0(__tapa_q0_w_buf_d0),
  .out_acquire_dout(__tapa_q0_w_acquire_dout),
  .out_acquire_empty_n(__tapa_q0_w_acquire_empty_n),
  .out_acquire_read(__tapa_q0_w_acquire_read),
  .out_release_din(__tapa_q0_w_release_din),
  .out_release_full_n(__tapa_q0_w_release_full_n),
  .out_release_write(__tapa_q0_w_release_write)
);

Drain_fsm __tapa_fsm_unit (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(ap_start),
  .ap_done(ap_done),
  .ap_idle(ap_idle),
  .ap_ready(ap_ready),
  .__tapa_i0_ap_start(__tapa_i0_ap_start),
  .__tapa_i0_ap_ready(__tapa_i0_ap_ready),
  .__tapa_i0_ap_done(__tapa_i0_ap_done),
  .__tapa_i0_ap_idle(__tapa_i0_ap_idle),
  .__tapa_i0_is_done(__tapa_i0_is_done),
  .__tapa_i0_dst_offset_in(dst_offset),
  .__tapa_i0_dst_offset(__tapa_i0_dst_offset),
  .__tapa_i0_n_arg_in(n),
  .__tapa_i0_n_arg(__tapa_i0_n_arg),
  .__tapa_i1_ap_start(__tapa_i1_ap_start),
  .__tapa_i1_ap_ready(__tapa_i1_ap_ready),
  .__tapa_i1_ap_done(__tapa_i1_ap_done),
  .__tapa_i1_ap_idle(__tapa_i1_ap_idle),
  .__tapa_i1_is_done(__tapa_i1_is_done),
  .__tapa_i1_n_arg_in(n),
  .__tapa_i1_n_arg(__tapa_i1_n_arg)
);

frame_channel #(
  .DATA_WIDTH(32),
  .FRAME(1024),
  .BANKS(2),
  .ADDR_WIDTH(18),
  .BANK_WIDTH(8),
  .W_VIEW(1),
  .R_VIEW(0)
) cols_fifo (
  .clk(ap_clk),
  .reset(ap_rst),
  .w_buf_address0(__tapa_q0_w_buf_address0),
  .w_buf_ce0(__tapa_q0_w_buf_ce0),
  .w_buf_we0(__tapa_q0_w_buf_we0),
  .w_buf_d0(__tapa_q0_w_buf_d0),
  .w_acquire_dout(__tapa_q0_w_acquire_dout),
  .w_acquire_empty_n(__tapa_q0_w_acquire_empty_n),
  .w_acquire_read(__tapa_q0_w_acquire_read),
  .w_release_full_n(__tapa_q0_w_release_full_n),
  .w_release_write(__tapa_q0_w_release_write),
  .if_din(33'd0),
  .if_write(1'd0),
  .r_buf_address0(18'd0),
  .r_buf_ce0(1'd0),
  .r_acquire_read(1'd0),
  .r_release_write(1'd0),
  .if_dout(__tapa_q0_dout),
  .if_empty_n(__tapa_q0_empty_n),
  .if_read(__tapa_q0_read)
);

assign ap_rst = !ap_rst_n;
assign m_axi_dst_ARCACHE = 4'b0011;
assign m_axi_dst_ARLOCK = 1'b0;
assign m_axi_dst_ARPROT = 3'b000;
assign m_axi_dst_ARQOS = 4'b0000;
assign m_axi_dst_AWCACHE = 4'b0011;
assign m_axi_dst_AWLOCK = 1'b0;
assign m_axi_dst_AWPROT = 3'b000;
assign m_axi_dst_AWQOS = 4'b0000;
endmodule //Drain
