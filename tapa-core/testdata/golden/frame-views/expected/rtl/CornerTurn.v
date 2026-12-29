module CornerTurn #(
  parameter C_S_AXI_CONTROL_DATA_WIDTH = 32,
  parameter C_S_AXI_CONTROL_ADDR_WIDTH = 6,
  parameter C_S_AXI_DATA_WIDTH = 32,
  parameter C_S_AXI_CONTROL_WSTRB_WIDTH = (32/8),
  parameter C_S_AXI_WSTRB_WIDTH = (32/8)
) (
  input wire s_axi_control_AWVALID,
  output wire s_axi_control_AWREADY,
  input wire [C_S_AXI_CONTROL_ADDR_WIDTH-1:0] s_axi_control_AWADDR,
  input wire s_axi_control_WVALID,
  output wire s_axi_control_WREADY,
  input wire [C_S_AXI_CONTROL_DATA_WIDTH-1:0] s_axi_control_WDATA,
  input wire [C_S_AXI_CONTROL_WSTRB_WIDTH-1:0] s_axi_control_WSTRB,
  input wire s_axi_control_ARVALID,
  output wire s_axi_control_ARREADY,
  input wire [C_S_AXI_CONTROL_ADDR_WIDTH-1:0] s_axi_control_ARADDR,
  output wire s_axi_control_RVALID,
  input wire s_axi_control_RREADY,
  output wire [C_S_AXI_CONTROL_DATA_WIDTH-1:0] s_axi_control_RDATA,
  output wire [1:0] s_axi_control_RRESP,
  output wire s_axi_control_BVALID,
  input wire s_axi_control_BREADY,
  output wire [1:0] s_axi_control_BRESP,
  input wire ap_clk,
  input wire ap_rst_n,
  output wire interrupt,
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
  output wire m_axi_dst_WVALID,
  output wire [63:0] m_axi_src_ARADDR,
  output wire [1:0] m_axi_src_ARBURST,
  output wire [3:0] m_axi_src_ARCACHE,
  output wire m_axi_src_ARID,
  output wire [7:0] m_axi_src_ARLEN,
  output wire m_axi_src_ARLOCK,
  output wire [2:0] m_axi_src_ARPROT,
  output wire [3:0] m_axi_src_ARQOS,
  input wire m_axi_src_ARREADY,
  output wire [2:0] m_axi_src_ARSIZE,
  output wire m_axi_src_ARVALID,
  output wire [63:0] m_axi_src_AWADDR,
  output wire [1:0] m_axi_src_AWBURST,
  output wire [3:0] m_axi_src_AWCACHE,
  output wire m_axi_src_AWID,
  output wire [7:0] m_axi_src_AWLEN,
  output wire m_axi_src_AWLOCK,
  output wire [2:0] m_axi_src_AWPROT,
  output wire [3:0] m_axi_src_AWQOS,
  input wire m_axi_src_AWREADY,
  output wire [2:0] m_axi_src_AWSIZE,
  output wire m_axi_src_AWVALID,
  input wire m_axi_src_BID,
  output wire m_axi_src_BREADY,
  input wire [1:0] m_axi_src_BRESP,
  input wire m_axi_src_BVALID,
  input wire [31:0] m_axi_src_RDATA,
  input wire m_axi_src_RID,
  input wire m_axi_src_RLAST,
  output wire m_axi_src_RREADY,
  input wire [1:0] m_axi_src_RRESP,
  input wire m_axi_src_RVALID,
  output wire [31:0] m_axi_src_WDATA,
  output wire m_axi_src_WLAST,
  input wire m_axi_src_WREADY,
  output wire [3:0] m_axi_src_WSTRB,
  output wire m_axi_src_WVALID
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
wire __tapa_i2_ap_start;
wire __tapa_i2_ap_ready;
wire __tapa_i2_ap_done;
wire __tapa_i2_ap_idle;
wire __tapa_i2_is_done;
wire [31:0] __tapa_i2_n_arg;
wire [63:0] __tapa_i2_src_offset;
wire __tapa_i3_ap_start;
wire __tapa_i3_ap_ready;
wire __tapa_i3_ap_done;
wire __tapa_i3_ap_idle;
wire __tapa_i3_is_done;
wire [31:0] __tapa_i3_n_arg;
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
wire [17:0] __tapa_q0_r_buf_address0;
wire __tapa_q0_r_buf_ce0;
wire [31:0] __tapa_q0_r_buf_q0;
wire [7:0] __tapa_q0_r_acquire_dout;
wire __tapa_q0_r_acquire_empty_n;
wire __tapa_q0_r_acquire_read;
wire __tapa_q0_r_release_din;
wire __tapa_q0_r_release_full_n;
wire __tapa_q0_r_release_write;
wire [32:0] __tapa_q1_din;
wire __tapa_q1_full_n;
wire __tapa_q1_write;
wire [17:0] __tapa_q1_r_buf_address0;
wire __tapa_q1_r_buf_ce0;
wire [31:0] __tapa_q1_r_buf_q0;
wire [7:0] __tapa_q1_r_acquire_dout;
wire __tapa_q1_r_acquire_empty_n;
wire __tapa_q1_r_acquire_read;
wire __tapa_q1_r_release_din;
wire __tapa_q1_r_release_full_n;
wire __tapa_q1_r_release_write;
wire [32:0] __tapa_q2_dout;
wire __tapa_q2_empty_n;
wire __tapa_q2_read;
wire [32:0] __tapa_q2_din;
wire __tapa_q2_full_n;
wire __tapa_q2_write;
wire ap_start;
wire ap_done;
wire ap_idle;
wire ap_ready;
wire [63:0] __tapa_reg_src_offset;
wire [63:0] __tapa_reg_dst_offset;
wire [31:0] __tapa_reg_n;

Drain Drain_0 (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(__tapa_i0_ap_start),
  .ap_done(__tapa_i0_ap_done),
  .ap_idle(__tapa_i0_ap_idle),
  .ap_ready(__tapa_i0_ap_ready),
  .dst_offset(__tapa_i0_dst_offset),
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
  .n(__tapa_i0_n_arg),
  .turned_s_dout(__tapa_q2_dout),
  .turned_peek_dout(__tapa_q2_dout),
  .turned_s_empty_n(__tapa_q2_empty_n),
  .turned_peek_empty_n(__tapa_q2_empty_n),
  .turned_s_read(__tapa_q2_read)
);

Emit Emit_0 (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(__tapa_i1_ap_start),
  .ap_done(__tapa_i1_ap_done),
  .ap_idle(__tapa_i1_ap_idle),
  .ap_ready(__tapa_i1_ap_ready),
  .n(__tapa_i1_n_arg),
  .once_buf_address0(__tapa_q0_r_buf_address0),
  .once_buf_ce0(__tapa_q0_r_buf_ce0),
  .once_buf_q0(__tapa_q0_r_buf_q0),
  .once_acquire_dout(__tapa_q0_r_acquire_dout),
  .once_acquire_empty_n(__tapa_q0_r_acquire_empty_n),
  .once_acquire_read(__tapa_q0_r_acquire_read),
  .once_release_din(__tapa_q0_r_release_din),
  .once_release_full_n(__tapa_q0_r_release_full_n),
  .once_release_write(__tapa_q0_r_release_write),
  .twice_s_din(__tapa_q2_din),
  .twice_s_full_n(__tapa_q2_full_n),
  .twice_s_write(__tapa_q2_write),
  .twice_peek(33'd0)
);

Load Load_0 (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(__tapa_i2_ap_start),
  .ap_done(__tapa_i2_ap_done),
  .ap_idle(__tapa_i2_ap_idle),
  .ap_ready(__tapa_i2_ap_ready),
  .n(__tapa_i2_n_arg),
  .out_s_din(__tapa_q1_din),
  .out_s_full_n(__tapa_q1_full_n),
  .out_s_write(__tapa_q1_write),
  .out_peek(33'd0),
  .src_r(__tapa_i2_src_offset),
  .m_axi_src_ARADDR(m_axi_src_ARADDR),
  .m_axi_src_ARBURST(m_axi_src_ARBURST),
  .m_axi_src_ARID(m_axi_src_ARID),
  .m_axi_src_ARLEN(m_axi_src_ARLEN),
  .m_axi_src_ARREADY(m_axi_src_ARREADY),
  .m_axi_src_ARSIZE(m_axi_src_ARSIZE),
  .m_axi_src_ARVALID(m_axi_src_ARVALID),
  .m_axi_src_AWADDR(m_axi_src_AWADDR),
  .m_axi_src_AWBURST(m_axi_src_AWBURST),
  .m_axi_src_AWID(m_axi_src_AWID),
  .m_axi_src_AWLEN(m_axi_src_AWLEN),
  .m_axi_src_AWREADY(m_axi_src_AWREADY),
  .m_axi_src_AWSIZE(m_axi_src_AWSIZE),
  .m_axi_src_AWVALID(m_axi_src_AWVALID),
  .m_axi_src_BID(m_axi_src_BID),
  .m_axi_src_BREADY(m_axi_src_BREADY),
  .m_axi_src_BRESP(m_axi_src_BRESP),
  .m_axi_src_BVALID(m_axi_src_BVALID),
  .m_axi_src_RDATA(m_axi_src_RDATA),
  .m_axi_src_RID(m_axi_src_RID),
  .m_axi_src_RLAST(m_axi_src_RLAST),
  .m_axi_src_RREADY(m_axi_src_RREADY),
  .m_axi_src_RRESP(m_axi_src_RRESP),
  .m_axi_src_RVALID(m_axi_src_RVALID),
  .m_axi_src_WDATA(m_axi_src_WDATA),
  .m_axi_src_WLAST(m_axi_src_WLAST),
  .m_axi_src_WREADY(m_axi_src_WREADY),
  .m_axi_src_WSTRB(m_axi_src_WSTRB),
  .m_axi_src_WVALID(m_axi_src_WVALID)
);

Turn Turn_0 (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(__tapa_i3_ap_start),
  .ap_done(__tapa_i3_ap_done),
  .ap_idle(__tapa_i3_ap_idle),
  .ap_ready(__tapa_i3_ap_ready),
  .in_buf_address0(__tapa_q1_r_buf_address0),
  .in_buf_ce0(__tapa_q1_r_buf_ce0),
  .in_buf_q0(__tapa_q1_r_buf_q0),
  .in_acquire_dout(__tapa_q1_r_acquire_dout),
  .in_acquire_empty_n(__tapa_q1_r_acquire_empty_n),
  .in_acquire_read(__tapa_q1_r_acquire_read),
  .in_release_din(__tapa_q1_r_release_din),
  .in_release_full_n(__tapa_q1_r_release_full_n),
  .in_release_write(__tapa_q1_r_release_write),
  .n(__tapa_i3_n_arg),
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

CornerTurn_fsm __tapa_fsm_unit (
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
  .__tapa_i0_dst_offset_in(__tapa_reg_dst_offset),
  .__tapa_i0_dst_offset(__tapa_i0_dst_offset),
  .__tapa_i0_n_arg_in(__tapa_reg_n),
  .__tapa_i0_n_arg(__tapa_i0_n_arg),
  .__tapa_i1_ap_start(__tapa_i1_ap_start),
  .__tapa_i1_ap_ready(__tapa_i1_ap_ready),
  .__tapa_i1_ap_done(__tapa_i1_ap_done),
  .__tapa_i1_ap_idle(__tapa_i1_ap_idle),
  .__tapa_i1_is_done(__tapa_i1_is_done),
  .__tapa_i1_n_arg_in(__tapa_reg_n),
  .__tapa_i1_n_arg(__tapa_i1_n_arg),
  .__tapa_i2_ap_start(__tapa_i2_ap_start),
  .__tapa_i2_ap_ready(__tapa_i2_ap_ready),
  .__tapa_i2_ap_done(__tapa_i2_ap_done),
  .__tapa_i2_ap_idle(__tapa_i2_ap_idle),
  .__tapa_i2_is_done(__tapa_i2_is_done),
  .__tapa_i2_n_arg_in(__tapa_reg_n),
  .__tapa_i2_n_arg(__tapa_i2_n_arg),
  .__tapa_i2_src_offset_in(__tapa_reg_src_offset),
  .__tapa_i2_src_offset(__tapa_i2_src_offset),
  .__tapa_i3_ap_start(__tapa_i3_ap_start),
  .__tapa_i3_ap_ready(__tapa_i3_ap_ready),
  .__tapa_i3_ap_done(__tapa_i3_ap_done),
  .__tapa_i3_ap_idle(__tapa_i3_ap_idle),
  .__tapa_i3_is_done(__tapa_i3_is_done),
  .__tapa_i3_n_arg_in(__tapa_reg_n),
  .__tapa_i3_n_arg(__tapa_i3_n_arg)
);

frame_channel #(
  .DATA_WIDTH(32),
  .FRAME(1024),
  .BANKS(2),
  .ADDR_WIDTH(18),
  .BANK_WIDTH(8),
  .W_VIEW(1),
  .R_VIEW(1)
) once_fifo (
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
  .r_buf_address0(__tapa_q0_r_buf_address0),
  .r_buf_ce0(__tapa_q0_r_buf_ce0),
  .r_buf_q0(__tapa_q0_r_buf_q0),
  .r_acquire_dout(__tapa_q0_r_acquire_dout),
  .r_acquire_empty_n(__tapa_q0_r_acquire_empty_n),
  .r_acquire_read(__tapa_q0_r_acquire_read),
  .r_release_full_n(__tapa_q0_r_release_full_n),
  .r_release_write(__tapa_q0_r_release_write),
  .if_read(1'd0)
);

frame_channel #(
  .DATA_WIDTH(32),
  .FRAME(1024),
  .BANKS(2),
  .ADDR_WIDTH(18),
  .BANK_WIDTH(8),
  .W_VIEW(0),
  .R_VIEW(1)
) rows_fifo (
  .clk(ap_clk),
  .reset(ap_rst),
  .w_buf_address0(18'd0),
  .w_buf_ce0(1'd0),
  .w_buf_we0(1'd0),
  .w_buf_d0(32'd0),
  .w_acquire_read(1'd0),
  .w_release_write(1'd0),
  .if_din(__tapa_q1_din),
  .if_full_n(__tapa_q1_full_n),
  .if_write(__tapa_q1_write),
  .r_buf_address0(__tapa_q1_r_buf_address0),
  .r_buf_ce0(__tapa_q1_r_buf_ce0),
  .r_buf_q0(__tapa_q1_r_buf_q0),
  .r_acquire_dout(__tapa_q1_r_acquire_dout),
  .r_acquire_empty_n(__tapa_q1_r_acquire_empty_n),
  .r_acquire_read(__tapa_q1_r_acquire_read),
  .r_release_full_n(__tapa_q1_r_release_full_n),
  .r_release_write(__tapa_q1_r_release_write),
  .if_read(1'd0)
);

fifo #(
  .DATA_WIDTH(33),
  .ADDR_WIDTH(1),
  .DEPTH(2)
) twice_fifo (
  .clk(ap_clk),
  .reset(ap_rst),
  .if_dout(__tapa_q2_dout),
  .if_empty_n(__tapa_q2_empty_n),
  .if_read(__tapa_q2_read),
  .if_read_ce(1'b1),
  .if_din(__tapa_q2_din),
  .if_full_n(__tapa_q2_full_n),
  .if_write(__tapa_q2_write),
  .if_write_ce(1'b1)
);

CornerTurn_control_s_axi #(
  .C_S_AXI_ADDR_WIDTH(C_S_AXI_CONTROL_ADDR_WIDTH),
  .C_S_AXI_DATA_WIDTH(C_S_AXI_CONTROL_DATA_WIDTH)
) control_s_axi_U (
  .ACLK(ap_clk),
  .ARESET(ap_rst),
  .ACLK_EN(1'b1),
  .AWVALID(s_axi_control_AWVALID),
  .AWREADY(s_axi_control_AWREADY),
  .AWADDR(s_axi_control_AWADDR),
  .WVALID(s_axi_control_WVALID),
  .WREADY(s_axi_control_WREADY),
  .WDATA(s_axi_control_WDATA),
  .WSTRB(s_axi_control_WSTRB),
  .ARVALID(s_axi_control_ARVALID),
  .ARREADY(s_axi_control_ARREADY),
  .ARADDR(s_axi_control_ARADDR),
  .RVALID(s_axi_control_RVALID),
  .RREADY(s_axi_control_RREADY),
  .RDATA(s_axi_control_RDATA),
  .RRESP(s_axi_control_RRESP),
  .BVALID(s_axi_control_BVALID),
  .BREADY(s_axi_control_BREADY),
  .BRESP(s_axi_control_BRESP),
  .ap_start(ap_start),
  .ap_done(ap_done),
  .ap_idle(ap_idle),
  .ap_ready(ap_ready),
  .interrupt(interrupt),
  .src_offset(__tapa_reg_src_offset),
  .dst_offset(__tapa_reg_dst_offset),
  .n(__tapa_reg_n)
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
assign m_axi_src_ARCACHE = 4'b0011;
assign m_axi_src_ARLOCK = 1'b0;
assign m_axi_src_ARPROT = 3'b000;
assign m_axi_src_ARQOS = 4'b0000;
assign m_axi_src_AWCACHE = 4'b0011;
assign m_axi_src_AWLOCK = 1'b0;
assign m_axi_src_AWPROT = 3'b000;
assign m_axi_src_AWQOS = 4'b0000;
endmodule //CornerTurn
