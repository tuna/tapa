/*

Copyright (c) 2014-2021 Alex Forencich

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

/*
 * Arbiter module
 */
module arbiter #
(
    parameter PORTS = 4,
    // select round robin arbitration
    parameter ARB_TYPE_ROUND_ROBIN = 0,
    // blocking arbiter enable
    parameter ARB_BLOCK = 0,
    // block on acknowledge assert when nonzero, request deassert when 0
    parameter ARB_BLOCK_ACK = 1,
    // LSB priority selection
    parameter ARB_LSB_HIGH_PRIORITY = 0
)
(
    input  wire                     clk,
    input  wire                     rst,

    input  wire [PORTS-1:0]         request,
    input  wire [PORTS-1:0]         acknowledge,

    output reg  [PORTS-1:0]         grant = 0,
    output reg                      grant_valid = 0,
    output reg  [(PORTS > 1 ? $clog2(PORTS) : 2)-1:0] grant_encoded = 0
);

reg [PORTS-1:0] mask = 0;
wire [1:0] valid;
wire [(PORTS > 1 ? $clog2(PORTS) : 2)-1:0] index [0:1];
wire [PORTS-1:0] onehot [0:1];

// Resolve the full and round-robin candidate sets in parallel.
genvar i;
generate
    for (i = 0; i < 2; i = i+1) begin : candidates
        priority_encoder #(
            .WIDTH(PORTS),
            .LSB_HIGH_PRIORITY(ARB_LSB_HIGH_PRIORITY)
        ) encoder (
            .input_unencoded(i == 0 ? request : request & mask),
            .output_valid(valid[i]),
            .output_encoded(index[i]),
            .output_unencoded(onehot[i])
        );
    end
endgenerate

wire hold = ARB_BLOCK != 0 && (ARB_BLOCK_ACK != 0 ?
    grant_valid && !(|(grant & acknowledge)) : |(grant & request));

reg masked;
always @* begin
    masked = 1'b0;
    if (valid[1])
        masked = ARB_TYPE_ROUND_ROBIN != 0;
end

always @(posedge clk) begin
    if (rst) begin
        grant <= 0;
        grant_valid <= 1'b0;
        grant_encoded <= 0;
        mask <= 0;
    end else if (hold) begin
        // Keep both the grant and the round-robin position.
    end else if (valid[0]) begin
        grant <= onehot[masked];
        grant_valid <= 1'b1;
        grant_encoded <= index[masked];
        if (ARB_TYPE_ROUND_ROBIN != 0) begin
            if (ARB_LSB_HIGH_PRIORITY != 0)
                mask <= {PORTS{1'b1}} << (index[masked] + 1);
            else
                mask <= ~({PORTS{1'b1}} << index[masked]);
        end
    end else begin
        grant <= 0;
        grant_valid <= 1'b0;
        grant_encoded <= 0;
    end
end

endmodule

`resetall
