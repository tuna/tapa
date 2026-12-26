module CornerTurn_fsm (
  input wire ap_clk,
  input wire ap_rst_n,
  input wire ap_start,
  output wire ap_done,
  output wire ap_ready,
  output wire ap_idle,
  output wire __tapa_i0_ap_start,
  input wire __tapa_i0_ap_ready,
  input wire __tapa_i0_ap_done,
  input wire __tapa_i0_ap_idle,
  output wire __tapa_i0_is_done,
  input wire [63:0] __tapa_i0_dst_offset_in,
  output wire [63:0] __tapa_i0_dst_offset,
  input wire [31:0] __tapa_i0_n_arg_in,
  output wire [31:0] __tapa_i0_n_arg,
  output wire __tapa_i1_ap_start,
  input wire __tapa_i1_ap_ready,
  input wire __tapa_i1_ap_done,
  input wire __tapa_i1_ap_idle,
  output wire __tapa_i1_is_done,
  input wire [31:0] __tapa_i1_n_arg_in,
  output wire [31:0] __tapa_i1_n_arg,
  output wire __tapa_i2_ap_start,
  input wire __tapa_i2_ap_ready,
  input wire __tapa_i2_ap_done,
  input wire __tapa_i2_ap_idle,
  output wire __tapa_i2_is_done,
  input wire [31:0] __tapa_i2_n_arg_in,
  output wire [31:0] __tapa_i2_n_arg,
  input wire [63:0] __tapa_i2_src_offset_in,
  output wire [63:0] __tapa_i2_src_offset,
  output wire __tapa_i3_ap_start,
  input wire __tapa_i3_ap_ready,
  input wire __tapa_i3_ap_done,
  input wire __tapa_i3_ap_idle,
  output wire __tapa_i3_is_done,
  input wire [31:0] __tapa_i3_n_arg_in,
  output wire [31:0] __tapa_i3_n_arg
);

reg [63:0] __tapa_i0_dst_offset_reg;
reg [31:0] __tapa_i0_n_arg_reg;
reg [31:0] __tapa_i1_n_arg_reg;
reg [31:0] __tapa_i2_n_arg_reg;
reg [63:0] __tapa_i2_src_offset_reg;
reg [31:0] __tapa_i3_n_arg_reg;
wire __tapa_start_q;
wire __tapa_done_q;

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) __tapa_i0_state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(__tapa_i0_ap_done),
  .child_ready(__tapa_i0_ap_ready),
  .child_idle(__tapa_i0_ap_idle),
  .child_start(__tapa_i0_ap_start),
  .completion(__tapa_i0_is_done)
);

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) __tapa_i1_state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(__tapa_i1_ap_done),
  .child_ready(__tapa_i1_ap_ready),
  .child_idle(__tapa_i1_ap_idle),
  .child_start(__tapa_i1_ap_start),
  .completion(__tapa_i1_is_done)
);

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) __tapa_i2_state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(__tapa_i2_ap_done),
  .child_ready(__tapa_i2_ap_ready),
  .child_idle(__tapa_i2_ap_idle),
  .child_start(__tapa_i2_ap_start),
  .completion(__tapa_i2_is_done)
);

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) __tapa_i3_state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(__tapa_i3_ap_done),
  .child_ready(__tapa_i3_ap_ready),
  .child_idle(__tapa_i3_ap_idle),
  .child_start(__tapa_i3_ap_start),
  .completion(__tapa_i3_is_done)
);

(* keep_hierarchy = "no" *) tapa_global_controller #(
  .DISTRIBUTED(0)
) __tapa_state (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(ap_start),
  .children_done((((__tapa_i0_is_done && __tapa_i1_is_done) && __tapa_i2_is_done) && __tapa_i3_is_done)),
  .children_clear(1'b1),
  .launch_start(__tapa_start_q),
  .launch_release(__tapa_done_q),
  .fabric_reset_n(),
  .ap_done(ap_done),
  .ap_ready(ap_ready),
  .ap_idle(ap_idle)
);

assign __tapa_i0_dst_offset = __tapa_i0_dst_offset_reg;
assign __tapa_i0_n_arg = __tapa_i0_n_arg_reg;
assign __tapa_i1_n_arg = __tapa_i1_n_arg_reg;
assign __tapa_i2_n_arg = __tapa_i2_n_arg_reg;
assign __tapa_i2_src_offset = __tapa_i2_src_offset_reg;
assign __tapa_i3_n_arg = __tapa_i3_n_arg_reg;
always @(posedge ap_clk) begin
  __tapa_i0_dst_offset_reg <= __tapa_i0_dst_offset_in;
end

always @(posedge ap_clk) begin
  __tapa_i0_n_arg_reg <= __tapa_i0_n_arg_in;
end

always @(posedge ap_clk) begin
  __tapa_i1_n_arg_reg <= __tapa_i1_n_arg_in;
end

always @(posedge ap_clk) begin
  __tapa_i2_n_arg_reg <= __tapa_i2_n_arg_in;
end

always @(posedge ap_clk) begin
  __tapa_i2_src_offset_reg <= __tapa_i2_src_offset_in;
end

always @(posedge ap_clk) begin
  __tapa_i3_n_arg_reg <= __tapa_i3_n_arg_in;
end

endmodule //CornerTurn_fsm
