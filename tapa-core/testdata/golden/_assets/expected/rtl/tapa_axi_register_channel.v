/*

Copyright (c) 2018 Alex Forencich

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
THE SOFTWARE.

*/

// Language: Verilog 2001

`resetall
`timescale 1ns / 1ps
`default_nettype none

// A single forward AXI payload and its reverse ready path. The payload
// contains every sideband field, so all fields advance on the same edge.
module tapa_axi_register_channel #(
    parameter WIDTH = 1,
    parameter REG_TYPE = 0
) (
    input  wire             clk,
    input  wire             rst,
    input  wire [WIDTH-1:0] s_data,
    input  wire             s_valid,
    output wire             s_ready,
    output wire [WIDTH-1:0] m_data,
    output wire             m_valid,
    input  wire             m_ready
);

generate
if (REG_TYPE > 1) begin : skid
    // One extra beat can arrive after the sink stalls because ready
    // travels back through a register.
    reg ready = 1'b0;
    reg valid = 1'b0;
    reg saved_valid = 1'b0;
    reg [WIDTH-1:0] data = {WIDTH{1'b0}};
    reg [WIDTH-1:0] saved_data = {WIDTH{1'b0}};

    assign s_ready = ready;
    assign m_valid = valid;
    assign m_data = data;

    always @(posedge clk) begin
        ready <= m_ready | (~saved_valid & (~valid | ~s_valid));
        if (ready) begin
            if (m_ready | ~valid) begin
                valid <= s_valid;
                data <= s_data;
            end else begin
                saved_valid <= s_valid;
                saved_data <= s_data;
            end
        end else if (m_ready) begin
            valid <= saved_valid;
            data <= saved_data;
            saved_valid <= 1'b0;
        end

        // Reset overrides the handshake only. The datapath still clocks.
        if (rst) begin
            ready <= 1'b0;
            valid <= 1'b0;
            saved_valid <= 1'b0;
        end
    end
end else if (REG_TYPE == 1) begin : simple
    // A single slot inserts a bubble between consecutive transfers.
    reg ready = 1'b0;
    reg valid = 1'b0;
    reg [WIDTH-1:0] data = {WIDTH{1'b0}};
    reg valid_next;

    assign s_ready = ready;
    assign m_valid = valid;
    assign m_data = data;

    always @* begin
        valid_next = valid;
        if (ready)
            valid_next = s_valid;
        else if (m_ready)
            valid_next = 1'b0;
    end

    always @(posedge clk) begin
        if (ready)
            data <= s_data;
        if (rst) begin
            ready <= 1'b0;
            valid <= 1'b0;
        end else begin
            ready <= !valid_next;
            valid <= valid_next;
        end
    end
end else begin : bypass
    assign s_ready = m_ready;
    assign m_valid = s_valid;
    assign m_data = s_data;
end
endgenerate

endmodule

`resetall
