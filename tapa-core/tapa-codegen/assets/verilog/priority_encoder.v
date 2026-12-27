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
 * Priority encoder module
 */
module priority_encoder #
(
    parameter WIDTH = 4,
    // LSB priority selection
    parameter LSB_HIGH_PRIORITY = 0
)
(
    input  wire [WIDTH-1:0]         input_unencoded,
    output wire                     output_valid,
    output wire [(WIDTH > 1 ? $clog2(WIDTH) : 2)-1:0] output_encoded,
    output wire [WIDTH-1:0]         output_unencoded
);

parameter LEVELS = WIDTH > 2 ? $clog2(WIDTH) : 1;
parameter W = 2**LEVELS;

// pad input to even power of two
wire [W-1:0] input_padded = {{W-WIDTH{1'b0}}, input_unencoded};

// Each node combines two equally sized subtrees. The chosen half
// supplies the high bit and its existing index supplies the low bits.
genvar l, n;
generate
    for (l = 0; l < LEVELS; l = l+1) begin : level
        localparam Pairs = W >> (l+1);
        wire [2*Pairs-1:0] inputs;
        wire [Pairs-1:0] valid;
        wire [Pairs*(l+1)-1:0] encoded;

        if (l == 0)
            assign inputs = input_padded;
        else
            assign inputs = level[l-1].valid;

        for (n = 0; n < Pairs; n = n+1) begin : pair
            wire high = LSB_HIGH_PRIORITY != 0 ? !inputs[2*n] : inputs[2*n+1];
            assign valid[n] = |inputs[2*n +: 2];
            assign encoded[n*(l+1)+l] = high;
            if (l > 0)
                assign encoded[n*(l+1) +: l] = high ?
                    level[l-1].encoded[(2*n+1)*l +: l] :
                    level[l-1].encoded[2*n*l +: l];
        end
    end
endgenerate

assign output_valid = level[LEVELS-1].valid;
assign output_encoded = {{(WIDTH == 1){1'b0}}, level[LEVELS-1].encoded};
assign output_unencoded = 1 << output_encoded;

endmodule

`resetall
