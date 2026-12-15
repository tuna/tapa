`default_nettype none

module generate_last #(
  parameter BurstLenWidth = 8
) (
  input wire clk,
  input wire rst,

  input  wire [BurstLenWidth-1:0] burst_len_dout,
  input  wire                     burst_len_empty_n,
  output reg                      burst_len_read,

  output reg  last_din,
  input  wire last_full_n,
  output reg  last_write
);

  reg busy;
  reg [BurstLenWidth-1:0] count, remaining;

  // The length gives the number of beats after the first one. Stalls
  // hold the current burst and leave the next length in its FIFO.
  always @* begin
    burst_len_read = 1'b0;
    last_write = 1'b0;
    if (last_full_n) begin
      if (!busy) begin
        if (burst_len_empty_n) burst_len_read = 1'b1;
        last_write = burst_len_read;
      end else begin
        last_write = 1'b1;
      end
    end
    remaining = burst_len_read ? burst_len_dout : count - 1'b1;
    last_din = last_write ? ~|remaining : 1'bx;
  end

  always @(posedge clk) begin
    if (rst) begin
      busy <= 1'b0;
      count <= 0;
    end else if (last_write) begin
      count <= remaining;
      if (last_din)
        busy <= 1'b0;
      else if (burst_len_read && |remaining)
        busy <= 1'b1;
    end
  end

endmodule  // generate_last

`default_nettype wire
