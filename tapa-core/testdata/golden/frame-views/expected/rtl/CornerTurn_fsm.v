module CornerTurn_fsm (
  input wire ap_clk,
  input wire ap_rst_n,
  input wire ap_start,
  output wire ap_done,
  output wire ap_ready,
  output wire ap_idle,
  output wire Drain_0__ap_start,
  input wire Drain_0__ap_ready,
  input wire Drain_0__ap_done,
  input wire Drain_0__ap_idle,
  output wire Drain_0__is_done,
  input wire [63:0] Drain_0__dst_offset_in,
  output wire [63:0] Drain_0__dst_offset,
  input wire [31:0] Drain_0__n_in,
  output wire [31:0] Drain_0__n,
  output wire Emit_0__ap_start,
  input wire Emit_0__ap_ready,
  input wire Emit_0__ap_done,
  input wire Emit_0__ap_idle,
  output wire Emit_0__is_done,
  input wire [31:0] Emit_0__n_in,
  output wire [31:0] Emit_0__n,
  output wire Load_0__ap_start,
  input wire Load_0__ap_ready,
  input wire Load_0__ap_done,
  input wire Load_0__ap_idle,
  output wire Load_0__is_done,
  input wire [31:0] Load_0__n_in,
  output wire [31:0] Load_0__n,
  input wire [63:0] Load_0__src_offset_in,
  output wire [63:0] Load_0__src_offset,
  output wire Turn_0__ap_start,
  input wire Turn_0__ap_ready,
  input wire Turn_0__ap_done,
  input wire Turn_0__ap_idle,
  output wire Turn_0__is_done,
  input wire [31:0] Turn_0__n_in,
  output wire [31:0] Turn_0__n
);

reg [63:0] Drain_0__dst_offset_reg;
reg [31:0] Drain_0__n_reg;
reg [31:0] Emit_0__n_reg;
reg [31:0] Load_0__n_reg;
reg [63:0] Load_0__src_offset_reg;
reg [31:0] Turn_0__n_reg;
wire __tapa_start_q;
wire __tapa_done_q;

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) Drain_0__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(Drain_0__ap_done),
  .child_ready(Drain_0__ap_ready),
  .child_idle(Drain_0__ap_idle),
  .child_start(Drain_0__ap_start),
  .completion(Drain_0__is_done)
);

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) Emit_0__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(Emit_0__ap_done),
  .child_ready(Emit_0__ap_ready),
  .child_idle(Emit_0__ap_idle),
  .child_start(Emit_0__ap_start),
  .completion(Emit_0__is_done)
);

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) Load_0__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(Load_0__ap_done),
  .child_ready(Load_0__ap_ready),
  .child_idle(Load_0__ap_idle),
  .child_start(Load_0__ap_start),
  .completion(Load_0__is_done)
);

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) Turn_0__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(Turn_0__ap_done),
  .child_ready(Turn_0__ap_ready),
  .child_idle(Turn_0__ap_idle),
  .child_start(Turn_0__ap_start),
  .completion(Turn_0__is_done)
);

(* keep_hierarchy = "no" *) tapa_global_controller #(
  .DISTRIBUTED(0)
) __tapa_state (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(ap_start),
  .children_done((((Drain_0__is_done && Emit_0__is_done) && Load_0__is_done) && Turn_0__is_done)),
  .children_clear(1'b1),
  .launch_start(__tapa_start_q),
  .launch_release(__tapa_done_q),
  .fabric_reset_n(),
  .ap_done(ap_done),
  .ap_ready(ap_ready),
  .ap_idle(ap_idle)
);

assign Drain_0__dst_offset = Drain_0__dst_offset_reg;
assign Drain_0__n = Drain_0__n_reg;
assign Emit_0__n = Emit_0__n_reg;
assign Load_0__n = Load_0__n_reg;
assign Load_0__src_offset = Load_0__src_offset_reg;
assign Turn_0__n = Turn_0__n_reg;
always @(posedge ap_clk) begin
  Drain_0__dst_offset_reg <= Drain_0__dst_offset_in;
end

always @(posedge ap_clk) begin
  Drain_0__n_reg <= Drain_0__n_in;
end

always @(posedge ap_clk) begin
  Emit_0__n_reg <= Emit_0__n_in;
end

always @(posedge ap_clk) begin
  Load_0__n_reg <= Load_0__n_in;
end

always @(posedge ap_clk) begin
  Load_0__src_offset_reg <= Load_0__src_offset_in;
end

always @(posedge ap_clk) begin
  Turn_0__n_reg <= Turn_0__n_in;
end

endmodule //CornerTurn_fsm
