module Emit_fsm (
  input wire ap_clk,
  input wire ap_rst_n,
  input wire ap_start,
  output wire ap_done,
  output wire ap_ready,
  output wire ap_idle,
  output wire TurnOut_0__ap_start,
  input wire TurnOut_0__ap_ready,
  input wire TurnOut_0__ap_done,
  input wire TurnOut_0__ap_idle,
  output wire TurnOut_0__is_done,
  input wire [31:0] TurnOut_0__n_in,
  output wire [31:0] TurnOut_0__n
);

reg [31:0] TurnOut_0__n_reg;
wire __tapa_start_q;
wire __tapa_done_q;

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) TurnOut_0__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(TurnOut_0__ap_done),
  .child_ready(TurnOut_0__ap_ready),
  .child_idle(TurnOut_0__ap_idle),
  .child_start(TurnOut_0__ap_start),
  .completion(TurnOut_0__is_done)
);

(* keep_hierarchy = "no" *) tapa_global_controller #(
  .DISTRIBUTED(0)
) __tapa_state (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(ap_start),
  .children_done(TurnOut_0__is_done),
  .children_clear(1'b1),
  .launch_start(__tapa_start_q),
  .launch_release(__tapa_done_q),
  .fabric_reset_n(),
  .ap_done(ap_done),
  .ap_ready(ap_ready),
  .ap_idle(ap_idle)
);

assign TurnOut_0__n = TurnOut_0__n_reg;
always @(posedge ap_clk) begin
  TurnOut_0__n_reg <= TurnOut_0__n_in;
end

endmodule //Emit_fsm
