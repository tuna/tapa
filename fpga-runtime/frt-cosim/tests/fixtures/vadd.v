module vadd (
    input wire [32:0] s_dout,
    input wire s_empty_n,
    output wire s_read,
    input wire [32:0] next_s_dout,
    input wire next_s_empty_n,
    output wire next_s_read,
    output wire [32:0] s_out_din,
    input wire s_out_full_n,
    output wire s_out_write,
    output wire [32:0] t_out_din,
    input wire t_out_full_n,
    output wire t_out_write
);
endmodule
