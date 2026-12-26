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

/*
 * TAPA change to the upstream RTL (verilog-axi 516bd5d): an S interface
 * takes the R valid routed to it by ID, not the raw R valid of the M
 * interface it is granted, so a memory may interleave read data across IDs,
 * as AXI allows; upstream's successor, taxi, does the same.
 */

// Language: Verilog 2001

`resetall
`timescale 1ns / 1ps
`default_nettype none

/*
 * AXI4 crossbar (read)
 */
module axi_crossbar_rd #(
    // Slave inputs and master outputs.
    parameter S_COUNT = 4, M_COUNT = 4,
    // Bus widths in bits. One strobe per byte by default.
    parameter DATA_WIDTH = 32, ADDR_WIDTH = 32, STRB_WIDTH = (DATA_WIDTH/8),
    // Master IDs also identify the originating slave interface.
    parameter S_ID_WIDTH = 8, M_ID_WIDTH = S_ID_WIDTH+$clog2(S_COUNT),

    // Each channel selects USER propagation and its bit width.
    parameter ARUSER_ENABLE = 0, ARUSER_WIDTH = 1,
    parameter RUSER_ENABLE = 0, RUSER_WIDTH = 1,

    // Each slave has separate 32-bit limits for active IDs and transactions.
    parameter S_THREADS = {S_COUNT{32'd2}},
    parameter S_ACCEPT = {S_COUNT{32'd16}},

    // Each master has M_REGIONS base addresses (ADDR_WIDTH bits) and
    // region widths (32 bits). An all-zero base vector selects the default layout.
    parameter M_REGIONS = 1,
    parameter M_BASE_ADDR = 0,
    parameter M_ADDR_WIDTH = {M_COUNT{{M_REGIONS{32'd24}}}},
    // One S_COUNT-bit connection mask per master.
    parameter M_CONNECT = {M_COUNT{{S_COUNT{1'b1}}}},
    // One 32-bit limit per master for concurrent transactions.
    parameter M_ISSUE = {M_COUNT{32'd4}},
    // One bit per master to reject nonsecure accesses using AxPROT.
    parameter M_SECURE = {M_COUNT{1'b0}},

    // Two bits per interface on each channel. S registers incoming requests
    // and outgoing responses. M registers the opposite directions.
    // Register type 0 bypasses the stage, 1 buffers, and 2 uses a skid buffer.
    parameter S_AR_REG_TYPE = {S_COUNT{2'd0}},
    parameter S_R_REG_TYPE = {S_COUNT{2'd2}},
    parameter M_AR_REG_TYPE = {M_COUNT{2'd1}},
    parameter M_R_REG_TYPE = {M_COUNT{2'd0}}
)
(
    input  wire                             clk,
    input  wire                             rst,

    /*
     * AXI slave interfaces
     */
    input  wire [S_COUNT*S_ID_WIDTH-1:0]    s_axi_arid,
    input  wire [S_COUNT*ADDR_WIDTH-1:0]    s_axi_araddr,
    input  wire [S_COUNT*8-1:0]             s_axi_arlen,
    input  wire [S_COUNT*3-1:0]             s_axi_arsize,
    input  wire [S_COUNT*2-1:0]             s_axi_arburst,
    input  wire [S_COUNT-1:0]               s_axi_arlock,
    input  wire [S_COUNT*4-1:0]             s_axi_arcache,
    input  wire [S_COUNT*3-1:0]             s_axi_arprot,
    input  wire [S_COUNT*4-1:0]             s_axi_arqos,
    input  wire [S_COUNT*ARUSER_WIDTH-1:0]  s_axi_aruser,
    input  wire [S_COUNT-1:0]               s_axi_arvalid,
    output wire [S_COUNT-1:0]               s_axi_arready,
    output wire [S_COUNT*S_ID_WIDTH-1:0]    s_axi_rid,
    output wire [S_COUNT*DATA_WIDTH-1:0]    s_axi_rdata,
    output wire [S_COUNT*2-1:0]             s_axi_rresp,
    output wire [S_COUNT-1:0]               s_axi_rlast,
    output wire [S_COUNT*RUSER_WIDTH-1:0]   s_axi_ruser,
    output wire [S_COUNT-1:0]               s_axi_rvalid,
    input  wire [S_COUNT-1:0]               s_axi_rready,

    /*
     * AXI master interfaces
     */
    output wire [M_COUNT*M_ID_WIDTH-1:0]    m_axi_arid,
    output wire [M_COUNT*ADDR_WIDTH-1:0]    m_axi_araddr,
    output wire [M_COUNT*8-1:0]             m_axi_arlen,
    output wire [M_COUNT*3-1:0]             m_axi_arsize,
    output wire [M_COUNT*2-1:0]             m_axi_arburst,
    output wire [M_COUNT-1:0]               m_axi_arlock,
    output wire [M_COUNT*4-1:0]             m_axi_arcache,
    output wire [M_COUNT*3-1:0]             m_axi_arprot,
    output wire [M_COUNT*4-1:0]             m_axi_arqos,
    output wire [M_COUNT*4-1:0]             m_axi_arregion,
    output wire [M_COUNT*ARUSER_WIDTH-1:0]  m_axi_aruser,
    output wire [M_COUNT-1:0]               m_axi_arvalid,
    input  wire [M_COUNT-1:0]               m_axi_arready,
    input  wire [M_COUNT*M_ID_WIDTH-1:0]    m_axi_rid,
    input  wire [M_COUNT*DATA_WIDTH-1:0]    m_axi_rdata,
    input  wire [M_COUNT*2-1:0]             m_axi_rresp,
    input  wire [M_COUNT-1:0]               m_axi_rlast,
    input  wire [M_COUNT*RUSER_WIDTH-1:0]   m_axi_ruser,
    input  wire [M_COUNT-1:0]               m_axi_rvalid,
    output wire [M_COUNT-1:0]               m_axi_rready
);

parameter CL_S_COUNT = $clog2(S_COUNT);
parameter CL_M_COUNT = $clog2(M_COUNT);
parameter M_COUNT_P1 = M_COUNT+1;
parameter CL_M_COUNT_P1 = $clog2(M_COUNT_P1);

// Keep response IDs, payload and sidebands together through the switch.
localparam RespWidth = 1 + DATA_WIDTH + 2 + RUSER_WIDTH;
localparam WriteWidth = 1;

wire [M_COUNT*(M_ID_WIDTH+RespWidth)-1:0] responses;
wire [S_COUNT*(S_ID_WIDTH+RespWidth)-1:0] replies;

genvar m, n;
generate
    for (m = 0; m < S_COUNT; m = m + 1) begin : s_ifaces
        wire [RUSER_WIDTH-1:0] ruser;
        assign s_axi_ruser[m*RUSER_WIDTH +: RUSER_WIDTH] = RUSER_ENABLE != 0 ? ruser : 0;
        assign {
            s_axi_rid[m*S_ID_WIDTH +: S_ID_WIDTH], s_axi_rlast[m],
            s_axi_rdata[m*DATA_WIDTH +: DATA_WIDTH],
            s_axi_rresp[m*2 +: 2], ruser
        } = replies[m*(S_ID_WIDTH+RespWidth) +: S_ID_WIDTH+RespWidth];
    end

    for (n = 0; n < M_COUNT; n = n + 1) begin : m_ifaces
        assign responses[n*(M_ID_WIDTH+RespWidth) +: M_ID_WIDTH+RespWidth] = {
            m_axi_rid[n*M_ID_WIDTH +: M_ID_WIDTH], m_axi_rlast[n],
            m_axi_rdata[n*DATA_WIDTH +: DATA_WIDTH],
            m_axi_rresp[n*2 +: 2],
            m_axi_ruser[n*RUSER_WIDTH +: RUSER_WIDTH]
        };
    end
endgenerate

tapa_axi_crossbar_path #(
    .WRITE(0), .S_COUNT(S_COUNT), .M_COUNT(M_COUNT), .ADDR_WIDTH(ADDR_WIDTH),
    .S_ID_WIDTH(S_ID_WIDTH), .M_ID_WIDTH(M_ID_WIDTH), .USER_WIDTH(RUSER_WIDTH),
    .S_THREADS(S_THREADS), .S_ACCEPT(S_ACCEPT), .M_REGIONS(M_REGIONS),
    .M_BASE_ADDR(M_BASE_ADDR), .M_ADDR_WIDTH(M_ADDR_WIDTH), .M_CONNECT(M_CONNECT),
    .M_ISSUE(M_ISSUE), .M_SECURE(M_SECURE),
    .S_A_REG_TYPE(S_AR_REG_TYPE), .M_A_REG_TYPE(M_AR_REG_TYPE),
    .S_R_REG_TYPE(S_R_REG_TYPE), .M_R_REG_TYPE(M_R_REG_TYPE),
    .CL_S_COUNT(CL_S_COUNT), .CL_M_COUNT(CL_M_COUNT),
    .M_COUNT_P1(M_COUNT_P1), .CL_M_COUNT_P1(CL_M_COUNT_P1),
    .AUSER_WIDTH(ARUSER_WIDTH), .AUSER_ENABLE(ARUSER_ENABLE),
    .RespWidth(RespWidth), .WriteWidth(WriteWidth)
) path (
    .clk(clk), .rst(rst),
    .s_aid(s_axi_arid), .s_aaddr(s_axi_araddr), .s_alen(s_axi_arlen),
    .s_asize(s_axi_arsize), .s_aburst(s_axi_arburst), .s_alock(s_axi_arlock),
    .s_acache(s_axi_arcache), .s_aprot(s_axi_arprot), .s_aqos(s_axi_arqos),
    .s_auser(s_axi_aruser), .s_avalid(s_axi_arvalid), .s_aready(s_axi_arready),
    .m_aid(m_axi_arid), .m_aaddr(m_axi_araddr), .m_alen(m_axi_arlen),
    .m_asize(m_axi_arsize), .m_aburst(m_axi_arburst), .m_alock(m_axi_arlock),
    .m_acache(m_axi_arcache), .m_aprot(m_axi_arprot), .m_aqos(m_axi_arqos),
    .m_aregion(m_axi_arregion), .m_auser(m_axi_aruser),
    .m_avalid(m_axi_arvalid), .m_aready(m_axi_arready),
    .s_resp(replies), .s_rvalid(s_axi_rvalid), .s_rready(s_axi_rready),
    .m_resp(responses), .m_rvalid(m_axi_rvalid), .m_rready(m_axi_rready),
    .s_write({S_COUNT{1'b0}}), .s_wvalid({S_COUNT{1'b0}}), .s_wready(),
    .m_write(), .m_wvalid(), .m_wready({M_COUNT{1'b0}})
);

endmodule

`resetall
