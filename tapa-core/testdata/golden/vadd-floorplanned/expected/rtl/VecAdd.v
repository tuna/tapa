module VecAdd #(
  parameter C_S_AXI_CONTROL_DATA_WIDTH = 32,
  parameter C_S_AXI_CONTROL_ADDR_WIDTH = 6
) (
  input wire ap_clk,
  input wire ap_rst_n,
  input wire ap_start,
  output wire ap_done,
  output wire ap_idle,
  output wire ap_ready,
  input wire s_axi_control_AWVALID,
  output wire s_axi_control_AWREADY,
  input wire [5:0] s_axi_control_AWADDR,
  input wire s_axi_control_WVALID,
  output wire s_axi_control_WREADY,
  input wire [31:0] s_axi_control_WDATA,
  input wire [3:0] s_axi_control_WSTRB,
  input wire s_axi_control_ARVALID,
  output wire s_axi_control_ARREADY,
  input wire [5:0] s_axi_control_ARADDR,
  output wire s_axi_control_RVALID,
  input wire s_axi_control_RREADY,
  output wire [31:0] s_axi_control_RDATA,
  output wire [1:0] s_axi_control_RRESP,
  output wire s_axi_control_BVALID,
  input wire s_axi_control_BREADY,
  output wire [1:0] s_axi_control_BRESP,
  output wire interrupt,
  output wire [63:0] m_axi_a_ARADDR,
  output wire [1:0] m_axi_a_ARBURST,
  output wire [3:0] m_axi_a_ARCACHE,
  output wire m_axi_a_ARID,
  output wire [7:0] m_axi_a_ARLEN,
  output wire m_axi_a_ARLOCK,
  output wire [2:0] m_axi_a_ARPROT,
  output wire [3:0] m_axi_a_ARQOS,
  input wire m_axi_a_ARREADY,
  output wire [2:0] m_axi_a_ARSIZE,
  output wire m_axi_a_ARVALID,
  output wire [63:0] m_axi_a_AWADDR,
  output wire [1:0] m_axi_a_AWBURST,
  output wire [3:0] m_axi_a_AWCACHE,
  output wire m_axi_a_AWID,
  output wire [7:0] m_axi_a_AWLEN,
  output wire m_axi_a_AWLOCK,
  output wire [2:0] m_axi_a_AWPROT,
  output wire [3:0] m_axi_a_AWQOS,
  input wire m_axi_a_AWREADY,
  output wire [2:0] m_axi_a_AWSIZE,
  output wire m_axi_a_AWVALID,
  input wire m_axi_a_BID,
  output wire m_axi_a_BREADY,
  input wire [1:0] m_axi_a_BRESP,
  input wire m_axi_a_BVALID,
  input wire [31:0] m_axi_a_RDATA,
  input wire m_axi_a_RID,
  input wire m_axi_a_RLAST,
  output wire m_axi_a_RREADY,
  input wire [1:0] m_axi_a_RRESP,
  input wire m_axi_a_RVALID,
  output wire [31:0] m_axi_a_WDATA,
  output wire m_axi_a_WLAST,
  input wire m_axi_a_WREADY,
  output wire [3:0] m_axi_a_WSTRB,
  output wire m_axi_a_WVALID,
  output wire [63:0] m_axi_b_ARADDR,
  output wire [1:0] m_axi_b_ARBURST,
  output wire [3:0] m_axi_b_ARCACHE,
  output wire m_axi_b_ARID,
  output wire [7:0] m_axi_b_ARLEN,
  output wire m_axi_b_ARLOCK,
  output wire [2:0] m_axi_b_ARPROT,
  output wire [3:0] m_axi_b_ARQOS,
  input wire m_axi_b_ARREADY,
  output wire [2:0] m_axi_b_ARSIZE,
  output wire m_axi_b_ARVALID,
  output wire [63:0] m_axi_b_AWADDR,
  output wire [1:0] m_axi_b_AWBURST,
  output wire [3:0] m_axi_b_AWCACHE,
  output wire m_axi_b_AWID,
  output wire [7:0] m_axi_b_AWLEN,
  output wire m_axi_b_AWLOCK,
  output wire [2:0] m_axi_b_AWPROT,
  output wire [3:0] m_axi_b_AWQOS,
  input wire m_axi_b_AWREADY,
  output wire [2:0] m_axi_b_AWSIZE,
  output wire m_axi_b_AWVALID,
  input wire m_axi_b_BID,
  output wire m_axi_b_BREADY,
  input wire [1:0] m_axi_b_BRESP,
  input wire m_axi_b_BVALID,
  input wire [31:0] m_axi_b_RDATA,
  input wire m_axi_b_RID,
  input wire m_axi_b_RLAST,
  output wire m_axi_b_RREADY,
  input wire [1:0] m_axi_b_RRESP,
  input wire m_axi_b_RVALID,
  output wire [31:0] m_axi_b_WDATA,
  output wire m_axi_b_WLAST,
  input wire m_axi_b_WREADY,
  output wire [3:0] m_axi_b_WSTRB,
  output wire m_axi_b_WVALID,
  output wire [63:0] m_axi_c_ARADDR,
  output wire [1:0] m_axi_c_ARBURST,
  output wire [3:0] m_axi_c_ARCACHE,
  output wire m_axi_c_ARID,
  output wire [7:0] m_axi_c_ARLEN,
  output wire m_axi_c_ARLOCK,
  output wire [2:0] m_axi_c_ARPROT,
  output wire [3:0] m_axi_c_ARQOS,
  input wire m_axi_c_ARREADY,
  output wire [2:0] m_axi_c_ARSIZE,
  output wire m_axi_c_ARVALID,
  output wire [63:0] m_axi_c_AWADDR,
  output wire [1:0] m_axi_c_AWBURST,
  output wire [3:0] m_axi_c_AWCACHE,
  output wire m_axi_c_AWID,
  output wire [7:0] m_axi_c_AWLEN,
  output wire m_axi_c_AWLOCK,
  output wire [2:0] m_axi_c_AWPROT,
  output wire [3:0] m_axi_c_AWQOS,
  input wire m_axi_c_AWREADY,
  output wire [2:0] m_axi_c_AWSIZE,
  output wire m_axi_c_AWVALID,
  input wire m_axi_c_BID,
  output wire m_axi_c_BREADY,
  input wire [1:0] m_axi_c_BRESP,
  input wire m_axi_c_BVALID,
  input wire [31:0] m_axi_c_RDATA,
  input wire m_axi_c_RID,
  input wire m_axi_c_RLAST,
  output wire m_axi_c_RREADY,
  input wire [1:0] m_axi_c_RRESP,
  input wire m_axi_c_RVALID,
  output wire [31:0] m_axi_c_WDATA,
  output wire m_axi_c_WLAST,
  input wire m_axi_c_WREADY,
  output wire [3:0] m_axi_c_WSTRB,
  output wire m_axi_c_WVALID
);

(* max_fanout = 256 *) wire ap_rst;
wire __tapa_i0_ap_start;
wire __tapa_i0_ap_done;
wire __tapa_i0_ap_idle;
wire __tapa_i0_ap_ready;
wire __tapa_i0_is_done;
wire [65:0] __tapa_ctl_Add_0__launch_input;
wire [65:0] __tapa_ctl_Add_0__launch_output;
wire __tapa_ctl_Add_0__reset_n;
wire __tapa_ctl_Add_0__local_completion;
wire [63:0] __tapa_ctl_Add_0__field0;
wire [63:0] __tapa_i0_n_arg;
wire __tapa_i1_ap_start;
wire __tapa_i1_ap_done;
wire __tapa_i1_ap_idle;
wire __tapa_i1_ap_ready;
wire __tapa_i1_is_done;
wire [65:0] __tapa_ctl_Mmap2Stream_0__launch_input;
wire [65:0] __tapa_ctl_Mmap2Stream_0__launch_output;
wire __tapa_ctl_Mmap2Stream_0__reset_n;
wire __tapa_ctl_Mmap2Stream_0__local_completion;
wire [63:0] __tapa_ctl_Mmap2Stream_0__field0;
wire [63:0] __tapa_i1_mmap_port_offset;
wire __tapa_i2_ap_start;
wire __tapa_i2_ap_done;
wire __tapa_i2_ap_idle;
wire __tapa_i2_ap_ready;
wire __tapa_i2_is_done;
wire [65:0] __tapa_ctl_Mmap2Stream_1__launch_input;
wire [65:0] __tapa_ctl_Mmap2Stream_1__launch_output;
wire __tapa_ctl_Mmap2Stream_1__reset_n;
wire __tapa_ctl_Mmap2Stream_1__local_completion;
wire [63:0] __tapa_ctl_Mmap2Stream_1__field0;
wire [63:0] __tapa_i2_mmap_port_offset;
wire __tapa_i3_ap_start;
wire __tapa_i3_ap_done;
wire __tapa_i3_ap_idle;
wire __tapa_i3_ap_ready;
wire __tapa_i3_is_done;
wire [65:0] __tapa_ctl_Stream2Mmap_0__launch_input;
wire [65:0] __tapa_ctl_Stream2Mmap_0__launch_output;
wire __tapa_ctl_Stream2Mmap_0__reset_n;
wire __tapa_ctl_Stream2Mmap_0__local_completion;
wire [63:0] __tapa_ctl_Stream2Mmap_0__field0;
wire [63:0] __tapa_i3_mmap_port_offset;
wire [32:0] __tapa_q0_dout;
wire __tapa_q0_empty_n;
wire __tapa_q0_read;
wire [32:0] __tapa_q0_din;
wire __tapa_q0_full_n;
wire __tapa_q0_write;
wire [32:0] __tapa_q1_dout;
wire __tapa_q1_empty_n;
wire __tapa_q1_read;
wire [32:0] __tapa_q1_din;
wire __tapa_q1_full_n;
wire __tapa_q1_write;
wire [32:0] __tapa_q2_dout;
wire __tapa_q2_empty_n;
wire __tapa_q2_read;
wire [32:0] __tapa_q2_din;
wire __tapa_q2_full_n;
wire __tapa_q2_write;
wire __tapa_ctl_start;
wire __tapa_ctl_release;
wire __tapa_ctl_children_done;
wire __tapa_ctl_children_clear;
wire __tapa_ctl_fabric_reset_n;
wire [63:0] a_offset;
wire [63:0] b_offset;
wire [63:0] c_offset;
wire [63:0] n;

tapa_local_controller #(
  .AUTORUN(0)
) __tapa_local_controller_Add_0 (
  .ap_clk(ap_clk),
  .reset_n(__tapa_ctl_Add_0__reset_n),
  .launch_start(__tapa_ctl_Add_0__launch_output[0]),
  .launch_release(__tapa_ctl_Add_0__launch_output[1]),
  .child_done(__tapa_i0_ap_done),
  .child_ready(__tapa_i0_ap_ready),
  .child_idle(__tapa_i0_ap_idle),
  .child_start(__tapa_i0_ap_start),
  .completion(__tapa_ctl_Add_0__local_completion)
);

Add Add_0 (
  .ap_clk(ap_clk),
  .ap_rst_n(__tapa_ctl_Add_0__reset_n),
  .ap_start(__tapa_i0_ap_start),
  .ap_done(__tapa_i0_ap_done),
  .ap_idle(__tapa_i0_ap_idle),
  .ap_ready(__tapa_i0_ap_ready),
  .a_dout(__tapa_q0_dout),
  .a_peek_dout(__tapa_q0_dout),
  .a_empty_n(__tapa_q0_empty_n),
  .a_peek_empty_n(__tapa_q0_empty_n),
  .a_read(__tapa_q0_read),
  .b_dout(__tapa_q1_dout),
  .b_peek_dout(__tapa_q1_dout),
  .b_empty_n(__tapa_q1_empty_n),
  .b_peek_empty_n(__tapa_q1_empty_n),
  .b_read(__tapa_q1_read),
  .c_din(__tapa_q2_din),
  .c_full_n(__tapa_q2_full_n),
  .c_write(__tapa_q2_write),
  .n(__tapa_i0_n_arg)
);

tapa_control_pipeline #(
  .WIDTH(66),
  .BODY_LEVEL(4)
) __tapa_control_Mmap2Stream_0_launch (
  .clk(ap_clk),
  .in_data(__tapa_ctl_Mmap2Stream_0__launch_input),
  .out_data(__tapa_ctl_Mmap2Stream_0__launch_output)
);

tapa_control_pipeline #(
  .WIDTH(1),
  .BODY_LEVEL(4)
) __tapa_control_Mmap2Stream_0_reset (
  .clk(ap_clk),
  .in_data(ap_rst_n),
  .out_data(__tapa_ctl_Mmap2Stream_0__reset_n)
);

tapa_local_controller #(
  .AUTORUN(0)
) __tapa_local_controller_Mmap2Stream_0 (
  .ap_clk(ap_clk),
  .reset_n(__tapa_ctl_Mmap2Stream_0__reset_n),
  .launch_start(__tapa_ctl_Mmap2Stream_0__launch_output[0]),
  .launch_release(__tapa_ctl_Mmap2Stream_0__launch_output[1]),
  .child_done(__tapa_i1_ap_done),
  .child_ready(__tapa_i1_ap_ready),
  .child_idle(__tapa_i1_ap_idle),
  .child_start(__tapa_i1_ap_start),
  .completion(__tapa_ctl_Mmap2Stream_0__local_completion)
);

tapa_control_pipeline #(
  .WIDTH(1),
  .BODY_LEVEL(4)
) __tapa_control_Mmap2Stream_0_completion (
  .clk(ap_clk),
  .in_data(__tapa_ctl_Mmap2Stream_0__local_completion),
  .out_data(__tapa_i1_is_done)
);

Mmap2Stream Mmap2Stream_0 (
  .ap_clk(ap_clk),
  .ap_rst_n(__tapa_ctl_Mmap2Stream_0__reset_n),
  .ap_start(__tapa_i1_ap_start),
  .ap_done(__tapa_i1_ap_done),
  .ap_idle(__tapa_i1_ap_idle),
  .ap_ready(__tapa_i1_ap_ready),
  .mmap_port_offset(__tapa_i1_mmap_port_offset),
  .m_axi_mmap_port_ARADDR(m_axi_a_ARADDR),
  .m_axi_mmap_port_ARBURST(m_axi_a_ARBURST),
  .m_axi_mmap_port_ARID(m_axi_a_ARID),
  .m_axi_mmap_port_ARLEN(m_axi_a_ARLEN),
  .m_axi_mmap_port_ARREADY(m_axi_a_ARREADY),
  .m_axi_mmap_port_ARSIZE(m_axi_a_ARSIZE),
  .m_axi_mmap_port_ARVALID(m_axi_a_ARVALID),
  .m_axi_mmap_port_AWADDR(m_axi_a_AWADDR),
  .m_axi_mmap_port_AWBURST(m_axi_a_AWBURST),
  .m_axi_mmap_port_AWID(m_axi_a_AWID),
  .m_axi_mmap_port_AWLEN(m_axi_a_AWLEN),
  .m_axi_mmap_port_AWREADY(m_axi_a_AWREADY),
  .m_axi_mmap_port_AWSIZE(m_axi_a_AWSIZE),
  .m_axi_mmap_port_AWVALID(m_axi_a_AWVALID),
  .m_axi_mmap_port_BID(m_axi_a_BID),
  .m_axi_mmap_port_BREADY(m_axi_a_BREADY),
  .m_axi_mmap_port_BRESP(m_axi_a_BRESP),
  .m_axi_mmap_port_BVALID(m_axi_a_BVALID),
  .m_axi_mmap_port_RDATA(m_axi_a_RDATA),
  .m_axi_mmap_port_RID(m_axi_a_RID),
  .m_axi_mmap_port_RLAST(m_axi_a_RLAST),
  .m_axi_mmap_port_RREADY(m_axi_a_RREADY),
  .m_axi_mmap_port_RRESP(m_axi_a_RRESP),
  .m_axi_mmap_port_RVALID(m_axi_a_RVALID),
  .m_axi_mmap_port_WDATA(m_axi_a_WDATA),
  .m_axi_mmap_port_WLAST(m_axi_a_WLAST),
  .m_axi_mmap_port_WREADY(m_axi_a_WREADY),
  .m_axi_mmap_port_WSTRB(m_axi_a_WSTRB),
  .m_axi_mmap_port_WVALID(m_axi_a_WVALID),
  .stream_port_din(__tapa_q0_din),
  .stream_port_full_n(__tapa_q0_full_n),
  .stream_port_write(__tapa_q0_write)
);

tapa_control_pipeline #(
  .WIDTH(66),
  .BODY_LEVEL(2)
) __tapa_control_Mmap2Stream_1_launch (
  .clk(ap_clk),
  .in_data(__tapa_ctl_Mmap2Stream_1__launch_input),
  .out_data(__tapa_ctl_Mmap2Stream_1__launch_output)
);

tapa_control_pipeline #(
  .WIDTH(1),
  .BODY_LEVEL(2)
) __tapa_control_Mmap2Stream_1_reset (
  .clk(ap_clk),
  .in_data(ap_rst_n),
  .out_data(__tapa_ctl_Mmap2Stream_1__reset_n)
);

tapa_local_controller #(
  .AUTORUN(0)
) __tapa_local_controller_Mmap2Stream_1 (
  .ap_clk(ap_clk),
  .reset_n(__tapa_ctl_Mmap2Stream_1__reset_n),
  .launch_start(__tapa_ctl_Mmap2Stream_1__launch_output[0]),
  .launch_release(__tapa_ctl_Mmap2Stream_1__launch_output[1]),
  .child_done(__tapa_i2_ap_done),
  .child_ready(__tapa_i2_ap_ready),
  .child_idle(__tapa_i2_ap_idle),
  .child_start(__tapa_i2_ap_start),
  .completion(__tapa_ctl_Mmap2Stream_1__local_completion)
);

tapa_control_pipeline #(
  .WIDTH(1),
  .BODY_LEVEL(6)
) __tapa_control_Mmap2Stream_1_completion (
  .clk(ap_clk),
  .in_data(__tapa_ctl_Mmap2Stream_1__local_completion),
  .out_data(__tapa_i2_is_done)
);

Mmap2Stream Mmap2Stream_1 (
  .ap_clk(ap_clk),
  .ap_rst_n(__tapa_ctl_Mmap2Stream_1__reset_n),
  .ap_start(__tapa_i2_ap_start),
  .ap_done(__tapa_i2_ap_done),
  .ap_idle(__tapa_i2_ap_idle),
  .ap_ready(__tapa_i2_ap_ready),
  .mmap_port_offset(__tapa_i2_mmap_port_offset),
  .m_axi_mmap_port_ARADDR(m_axi_b_ARADDR),
  .m_axi_mmap_port_ARBURST(m_axi_b_ARBURST),
  .m_axi_mmap_port_ARID(m_axi_b_ARID),
  .m_axi_mmap_port_ARLEN(m_axi_b_ARLEN),
  .m_axi_mmap_port_ARREADY(m_axi_b_ARREADY),
  .m_axi_mmap_port_ARSIZE(m_axi_b_ARSIZE),
  .m_axi_mmap_port_ARVALID(m_axi_b_ARVALID),
  .m_axi_mmap_port_AWADDR(m_axi_b_AWADDR),
  .m_axi_mmap_port_AWBURST(m_axi_b_AWBURST),
  .m_axi_mmap_port_AWID(m_axi_b_AWID),
  .m_axi_mmap_port_AWLEN(m_axi_b_AWLEN),
  .m_axi_mmap_port_AWREADY(m_axi_b_AWREADY),
  .m_axi_mmap_port_AWSIZE(m_axi_b_AWSIZE),
  .m_axi_mmap_port_AWVALID(m_axi_b_AWVALID),
  .m_axi_mmap_port_BID(m_axi_b_BID),
  .m_axi_mmap_port_BREADY(m_axi_b_BREADY),
  .m_axi_mmap_port_BRESP(m_axi_b_BRESP),
  .m_axi_mmap_port_BVALID(m_axi_b_BVALID),
  .m_axi_mmap_port_RDATA(m_axi_b_RDATA),
  .m_axi_mmap_port_RID(m_axi_b_RID),
  .m_axi_mmap_port_RLAST(m_axi_b_RLAST),
  .m_axi_mmap_port_RREADY(m_axi_b_RREADY),
  .m_axi_mmap_port_RRESP(m_axi_b_RRESP),
  .m_axi_mmap_port_RVALID(m_axi_b_RVALID),
  .m_axi_mmap_port_WDATA(m_axi_b_WDATA),
  .m_axi_mmap_port_WLAST(m_axi_b_WLAST),
  .m_axi_mmap_port_WREADY(m_axi_b_WREADY),
  .m_axi_mmap_port_WSTRB(m_axi_b_WSTRB),
  .m_axi_mmap_port_WVALID(m_axi_b_WVALID),
  .stream_port_din(__tapa_q1_din),
  .stream_port_full_n(__tapa_q1_full_n),
  .stream_port_write(__tapa_q1_write)
);

tapa_local_controller #(
  .AUTORUN(0)
) __tapa_local_controller_Stream2Mmap_0 (
  .ap_clk(ap_clk),
  .reset_n(__tapa_ctl_Stream2Mmap_0__reset_n),
  .launch_start(__tapa_ctl_Stream2Mmap_0__launch_output[0]),
  .launch_release(__tapa_ctl_Stream2Mmap_0__launch_output[1]),
  .child_done(__tapa_i3_ap_done),
  .child_ready(__tapa_i3_ap_ready),
  .child_idle(__tapa_i3_ap_idle),
  .child_start(__tapa_i3_ap_start),
  .completion(__tapa_ctl_Stream2Mmap_0__local_completion)
);

Stream2Mmap Stream2Mmap_0 (
  .ap_clk(ap_clk),
  .ap_rst_n(__tapa_ctl_Stream2Mmap_0__reset_n),
  .ap_start(__tapa_i3_ap_start),
  .ap_done(__tapa_i3_ap_done),
  .ap_idle(__tapa_i3_ap_idle),
  .ap_ready(__tapa_i3_ap_ready),
  .mmap_port_offset(__tapa_i3_mmap_port_offset),
  .m_axi_mmap_port_ARADDR(m_axi_c_ARADDR),
  .m_axi_mmap_port_ARBURST(m_axi_c_ARBURST),
  .m_axi_mmap_port_ARID(m_axi_c_ARID),
  .m_axi_mmap_port_ARLEN(m_axi_c_ARLEN),
  .m_axi_mmap_port_ARREADY(m_axi_c_ARREADY),
  .m_axi_mmap_port_ARSIZE(m_axi_c_ARSIZE),
  .m_axi_mmap_port_ARVALID(m_axi_c_ARVALID),
  .m_axi_mmap_port_AWADDR(m_axi_c_AWADDR),
  .m_axi_mmap_port_AWBURST(m_axi_c_AWBURST),
  .m_axi_mmap_port_AWID(m_axi_c_AWID),
  .m_axi_mmap_port_AWLEN(m_axi_c_AWLEN),
  .m_axi_mmap_port_AWREADY(m_axi_c_AWREADY),
  .m_axi_mmap_port_AWSIZE(m_axi_c_AWSIZE),
  .m_axi_mmap_port_AWVALID(m_axi_c_AWVALID),
  .m_axi_mmap_port_BID(m_axi_c_BID),
  .m_axi_mmap_port_BREADY(m_axi_c_BREADY),
  .m_axi_mmap_port_BRESP(m_axi_c_BRESP),
  .m_axi_mmap_port_BVALID(m_axi_c_BVALID),
  .m_axi_mmap_port_RDATA(m_axi_c_RDATA),
  .m_axi_mmap_port_RID(m_axi_c_RID),
  .m_axi_mmap_port_RLAST(m_axi_c_RLAST),
  .m_axi_mmap_port_RREADY(m_axi_c_RREADY),
  .m_axi_mmap_port_RRESP(m_axi_c_RRESP),
  .m_axi_mmap_port_RVALID(m_axi_c_RVALID),
  .m_axi_mmap_port_WDATA(m_axi_c_WDATA),
  .m_axi_mmap_port_WLAST(m_axi_c_WLAST),
  .m_axi_mmap_port_WREADY(m_axi_c_WREADY),
  .m_axi_mmap_port_WSTRB(m_axi_c_WSTRB),
  .m_axi_mmap_port_WVALID(m_axi_c_WVALID),
  .stream_port_dout(__tapa_q2_dout),
  .stream_port_peek_dout(__tapa_q2_dout),
  .stream_port_empty_n(__tapa_q2_empty_n),
  .stream_port_peek_empty_n(__tapa_q2_empty_n),
  .stream_port_read(__tapa_q2_read)
);

tapa_hs_pipeline #(
  .DATA_WIDTH(33),
  .DEPTH(2),
  .BODY_LEVEL(4)
) a_q_VecAdd_fifo (
  .clk(ap_clk),
  .reset(ap_rst),
  .if_dout(__tapa_q0_dout),
  .if_empty_n(__tapa_q0_empty_n),
  .if_read(__tapa_q0_read),
  .if_read_ce(1'b1),
  .if_din(__tapa_q0_din),
  .if_full_n(__tapa_q0_full_n),
  .if_write(__tapa_q0_write),
  .if_write_ce(1'b1)
);

tapa_hs_pipeline #(
  .DATA_WIDTH(33),
  .DEPTH(2),
  .BODY_LEVEL(6)
) b_q_VecAdd_fifo (
  .clk(ap_clk),
  .reset(ap_rst),
  .if_dout(__tapa_q1_dout),
  .if_empty_n(__tapa_q1_empty_n),
  .if_read(__tapa_q1_read),
  .if_read_ce(1'b1),
  .if_din(__tapa_q1_din),
  .if_full_n(__tapa_q1_full_n),
  .if_write(__tapa_q1_write),
  .if_write_ce(1'b1)
);

fifo_almost_full #(
  .DATA_WIDTH(33),
  .ADDR_WIDTH(3),
  .DEPTH(7),
  .GRACE_PERIOD(1)
) c_q_VecAdd_fifo (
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

tapa_global_controller #(
  .FLUSH_CYCLES(14)
) __tapa_global_controller (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(ap_start),
  .children_done(__tapa_ctl_children_done),
  .children_clear(__tapa_ctl_children_clear),
  .launch_start(__tapa_ctl_start),
  .launch_release(__tapa_ctl_release),
  .fabric_reset_n(__tapa_ctl_fabric_reset_n),
  .ap_done(ap_done),
  .ap_ready(ap_ready),
  .ap_idle(ap_idle)
);

VecAdd_control_s_axi #(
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
  .a_offset(a_offset),
  .b_offset(b_offset),
  .c_offset(c_offset),
  .n(n)
);

assign ap_rst = !__tapa_ctl_fabric_reset_n;
assign __tapa_ctl_Add_0__field0 = n;
assign __tapa_ctl_Add_0__launch_input = {__tapa_ctl_Add_0__field0, __tapa_ctl_release, __tapa_ctl_start};
assign __tapa_ctl_Add_0__launch_output = __tapa_ctl_Add_0__launch_input;
assign __tapa_ctl_Add_0__reset_n = ap_rst_n;
assign __tapa_i0_n_arg = __tapa_ctl_Add_0__launch_output[65:2];
assign __tapa_i0_is_done = __tapa_ctl_Add_0__local_completion;
assign __tapa_ctl_Mmap2Stream_0__field0 = a_offset;
assign __tapa_ctl_Mmap2Stream_0__launch_input = {__tapa_ctl_Mmap2Stream_0__field0, __tapa_ctl_release, __tapa_ctl_start};
assign __tapa_i1_mmap_port_offset = __tapa_ctl_Mmap2Stream_0__launch_output[65:2];
assign __tapa_ctl_Mmap2Stream_1__field0 = b_offset;
assign __tapa_ctl_Mmap2Stream_1__launch_input = {__tapa_ctl_Mmap2Stream_1__field0, __tapa_ctl_release, __tapa_ctl_start};
assign __tapa_i2_mmap_port_offset = __tapa_ctl_Mmap2Stream_1__launch_output[65:2];
assign __tapa_ctl_Stream2Mmap_0__field0 = c_offset;
assign __tapa_ctl_Stream2Mmap_0__launch_input = {__tapa_ctl_Stream2Mmap_0__field0, __tapa_ctl_release, __tapa_ctl_start};
assign __tapa_ctl_Stream2Mmap_0__launch_output = __tapa_ctl_Stream2Mmap_0__launch_input;
assign __tapa_ctl_Stream2Mmap_0__reset_n = ap_rst_n;
assign __tapa_i3_mmap_port_offset = __tapa_ctl_Stream2Mmap_0__launch_output[65:2];
assign __tapa_i3_is_done = __tapa_ctl_Stream2Mmap_0__local_completion;
assign m_axi_a_AWLOCK = 1'b0;
assign m_axi_a_AWCACHE = 4'b0011;
assign m_axi_a_AWPROT = 3'b000;
assign m_axi_a_AWQOS = 4'b0000;
assign m_axi_a_ARLOCK = 1'b0;
assign m_axi_a_ARCACHE = 4'b0011;
assign m_axi_a_ARPROT = 3'b000;
assign m_axi_a_ARQOS = 4'b0000;
assign m_axi_b_AWLOCK = 1'b0;
assign m_axi_b_AWCACHE = 4'b0011;
assign m_axi_b_AWPROT = 3'b000;
assign m_axi_b_AWQOS = 4'b0000;
assign m_axi_b_ARLOCK = 1'b0;
assign m_axi_b_ARCACHE = 4'b0011;
assign m_axi_b_ARPROT = 3'b000;
assign m_axi_b_ARQOS = 4'b0000;
assign m_axi_c_AWLOCK = 1'b0;
assign m_axi_c_AWCACHE = 4'b0011;
assign m_axi_c_AWPROT = 3'b000;
assign m_axi_c_AWQOS = 4'b0000;
assign m_axi_c_ARLOCK = 1'b0;
assign m_axi_c_ARCACHE = 4'b0011;
assign m_axi_c_ARPROT = 3'b000;
assign m_axi_c_ARQOS = 4'b0000;
assign __tapa_ctl_children_done = (((__tapa_i0_is_done && __tapa_i1_is_done) && __tapa_i2_is_done) && __tapa_i3_is_done);
assign __tapa_ctl_children_clear = (((!__tapa_i0_is_done && !__tapa_i1_is_done) && !__tapa_i2_is_done) && !__tapa_i3_is_done);
endmodule //VecAdd
