module AsyncTop_fsm (
  input wire ap_clk,
  input wire ap_rst_n,
  input wire ap_start,
  output wire ap_done,
  output wire ap_ready,
  output wire ap_idle,
  output wire AsyncReader_0__ap_start,
  input wire AsyncReader_0__ap_ready,
  input wire AsyncReader_0__ap_done,
  input wire AsyncReader_0__ap_idle,
  output wire AsyncReader_0__is_done,
  input wire [63:0] AsyncReader_0__mem_offset_in,
  output wire [63:0] AsyncReader_0__mem_offset,
  input wire [63:0] AsyncReader_0__n_in,
  output wire [63:0] AsyncReader_0__n
);

reg [63:0] AsyncReader_0__mem_offset_reg;
reg [63:0] AsyncReader_0__n_reg;
wire __tapa_start_q;
wire __tapa_done_q;

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) AsyncReader_0__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(AsyncReader_0__ap_done),
  .child_ready(AsyncReader_0__ap_ready),
  .child_idle(AsyncReader_0__ap_idle),
  .child_start(AsyncReader_0__ap_start),
  .completion(AsyncReader_0__is_done)
);

(* keep_hierarchy = "no" *) tapa_global_controller #(
  .DISTRIBUTED(0)
) __tapa_state (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(ap_start),
  .children_done(AsyncReader_0__is_done),
  .children_clear(1'b1),
  .launch_start(__tapa_start_q),
  .launch_release(__tapa_done_q),
  .fabric_reset_n(),
  .ap_done(ap_done),
  .ap_ready(ap_ready),
  .ap_idle(ap_idle)
);

assign AsyncReader_0__mem_offset = AsyncReader_0__mem_offset_reg;
assign AsyncReader_0__n = AsyncReader_0__n_reg;
always @(posedge ap_clk) begin
  AsyncReader_0__mem_offset_reg <= AsyncReader_0__mem_offset_in;
end

always @(posedge ap_clk) begin
  AsyncReader_0__n_reg <= AsyncReader_0__n_in;
end

endmodule //AsyncTop_fsm
