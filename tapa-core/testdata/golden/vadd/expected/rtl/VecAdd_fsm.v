module VecAdd_fsm (
  input wire ap_clk,
  input wire ap_rst_n,
  input wire ap_start,
  output wire ap_done,
  output wire ap_ready,
  output wire ap_idle,
  output wire Add_0__ap_start,
  input wire Add_0__ap_ready,
  input wire Add_0__ap_done,
  input wire Add_0__ap_idle,
  output wire Add_0__is_done,
  input wire [63:0] Add_0__n_in,
  output wire [63:0] Add_0__n,
  output wire Mmap2Stream_0__ap_start,
  input wire Mmap2Stream_0__ap_ready,
  input wire Mmap2Stream_0__ap_done,
  input wire Mmap2Stream_0__ap_idle,
  output wire Mmap2Stream_0__is_done,
  input wire [63:0] Mmap2Stream_0__mmap_port_offset_in,
  output wire [63:0] Mmap2Stream_0__mmap_port_offset,
  output wire Mmap2Stream_1__ap_start,
  input wire Mmap2Stream_1__ap_ready,
  input wire Mmap2Stream_1__ap_done,
  input wire Mmap2Stream_1__ap_idle,
  output wire Mmap2Stream_1__is_done,
  input wire [63:0] Mmap2Stream_1__mmap_port_offset_in,
  output wire [63:0] Mmap2Stream_1__mmap_port_offset,
  output wire Stream2Mmap_0__ap_start,
  input wire Stream2Mmap_0__ap_ready,
  input wire Stream2Mmap_0__ap_done,
  input wire Stream2Mmap_0__ap_idle,
  output wire Stream2Mmap_0__is_done,
  input wire [63:0] Stream2Mmap_0__mmap_port_offset_in,
  output wire [63:0] Stream2Mmap_0__mmap_port_offset
);

reg [63:0] Add_0__n_reg;
reg [63:0] Mmap2Stream_0__mmap_port_offset_reg;
reg [63:0] Mmap2Stream_1__mmap_port_offset_reg;
reg [63:0] Stream2Mmap_0__mmap_port_offset_reg;
wire __tapa_start_q;
wire __tapa_done_q;

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) Add_0__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(Add_0__ap_done),
  .child_ready(Add_0__ap_ready),
  .child_idle(Add_0__ap_idle),
  .child_start(Add_0__ap_start),
  .completion(Add_0__is_done)
);

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) Mmap2Stream_0__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(Mmap2Stream_0__ap_done),
  .child_ready(Mmap2Stream_0__ap_ready),
  .child_idle(Mmap2Stream_0__ap_idle),
  .child_start(Mmap2Stream_0__ap_start),
  .completion(Mmap2Stream_0__is_done)
);

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) Mmap2Stream_1__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(Mmap2Stream_1__ap_done),
  .child_ready(Mmap2Stream_1__ap_ready),
  .child_idle(Mmap2Stream_1__ap_idle),
  .child_start(Mmap2Stream_1__ap_start),
  .completion(Mmap2Stream_1__is_done)
);

(* keep_hierarchy = "no" *) tapa_local_controller #(
  .AUTORUN(0),
  .DISTRIBUTED(0)
) Stream2Mmap_0__state (
  .ap_clk(ap_clk),
  .reset_n(ap_rst_n),
  .launch_start(ap_start),
  .launch_release(__tapa_done_q),
  .child_done(Stream2Mmap_0__ap_done),
  .child_ready(Stream2Mmap_0__ap_ready),
  .child_idle(Stream2Mmap_0__ap_idle),
  .child_start(Stream2Mmap_0__ap_start),
  .completion(Stream2Mmap_0__is_done)
);

(* keep_hierarchy = "no" *) tapa_global_controller #(
  .DISTRIBUTED(0)
) __tapa_state (
  .ap_clk(ap_clk),
  .ap_rst_n(ap_rst_n),
  .ap_start(ap_start),
  .children_done((((Add_0__is_done && Mmap2Stream_0__is_done) && Mmap2Stream_1__is_done) && Stream2Mmap_0__is_done)),
  .children_clear(1'b1),
  .launch_start(__tapa_start_q),
  .launch_release(__tapa_done_q),
  .fabric_reset_n(),
  .ap_done(ap_done),
  .ap_ready(ap_ready),
  .ap_idle(ap_idle)
);

assign Add_0__n = Add_0__n_reg;
assign Mmap2Stream_0__mmap_port_offset = Mmap2Stream_0__mmap_port_offset_reg;
assign Mmap2Stream_1__mmap_port_offset = Mmap2Stream_1__mmap_port_offset_reg;
assign Stream2Mmap_0__mmap_port_offset = Stream2Mmap_0__mmap_port_offset_reg;
always @(posedge ap_clk) begin
  Add_0__n_reg <= Add_0__n_in;
end

always @(posedge ap_clk) begin
  Mmap2Stream_0__mmap_port_offset_reg <= Mmap2Stream_0__mmap_port_offset_in;
end

always @(posedge ap_clk) begin
  Mmap2Stream_1__mmap_port_offset_reg <= Mmap2Stream_1__mmap_port_offset_in;
end

always @(posedge ap_clk) begin
  Stream2Mmap_0__mmap_port_offset_reg <= Stream2Mmap_0__mmap_port_offset_in;
end

endmodule //VecAdd_fsm
