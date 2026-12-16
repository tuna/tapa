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

/*
 * AXI4 crossbar (write)
 */
module axi_crossbar_wr #
(
    // Number of AXI inputs (slave interfaces)
    parameter S_COUNT = 4,
    // Number of AXI outputs (master interfaces)
    parameter M_COUNT = 4,
    // Width of data bus in bits
    parameter DATA_WIDTH = 32,
    // Width of address bus in bits
    parameter ADDR_WIDTH = 32,
    // Width of wstrb (width of data bus in words)
    parameter STRB_WIDTH = (DATA_WIDTH/8),
    // Input ID field width (from AXI masters)
    parameter S_ID_WIDTH = 8,
    // Output ID field width (towards AXI slaves)
    // Additional bits required for response routing
    parameter M_ID_WIDTH = S_ID_WIDTH+$clog2(S_COUNT),
    // Propagate awuser signal
    parameter AWUSER_ENABLE = 0,
    // Width of awuser signal
    parameter AWUSER_WIDTH = 1,
    // Propagate wuser signal
    parameter WUSER_ENABLE = 0,
    // Width of wuser signal
    parameter WUSER_WIDTH = 1,
    // Propagate buser signal
    parameter BUSER_ENABLE = 0,
    // Width of buser signal
    parameter BUSER_WIDTH = 1,
    // Number of concurrent unique IDs for each slave interface
    // S_COUNT concatenated fields of 32 bits
    parameter S_THREADS = {S_COUNT{32'd2}},
    // Number of concurrent operations for each slave interface
    // S_COUNT concatenated fields of 32 bits
    parameter S_ACCEPT = {S_COUNT{32'd16}},
    // Number of regions per master interface
    parameter M_REGIONS = 1,
    // Master interface base addresses
    // M_COUNT concatenated fields of M_REGIONS concatenated fields of ADDR_WIDTH bits
    // set to zero for default addressing based on M_ADDR_WIDTH
    parameter M_BASE_ADDR = 0,
    // Master interface address widths
    // M_COUNT concatenated fields of M_REGIONS concatenated fields of 32 bits
    parameter M_ADDR_WIDTH = {M_COUNT{{M_REGIONS{32'd24}}}},
    // Write connections between interfaces
    // M_COUNT concatenated fields of S_COUNT bits
    parameter M_CONNECT = {M_COUNT{{S_COUNT{1'b1}}}},
    // Number of concurrent operations for each master interface
    // M_COUNT concatenated fields of 32 bits
    parameter M_ISSUE = {M_COUNT{32'd4}},
    // Secure master (fail operations based on awprot/arprot)
    // M_COUNT bits
    parameter M_SECURE = {M_COUNT{1'b0}},
    // Slave interface AW channel register type (input)
    // 0 to bypass, 1 for simple buffer, 2 for skid buffer
    parameter S_AW_REG_TYPE = {S_COUNT{2'd0}},
    // Slave interface W channel register type (input)
    // 0 to bypass, 1 for simple buffer, 2 for skid buffer
    parameter S_W_REG_TYPE = {S_COUNT{2'd0}},
    // Slave interface B channel register type (output)
    // 0 to bypass, 1 for simple buffer, 2 for skid buffer
    parameter S_B_REG_TYPE = {S_COUNT{2'd1}},
    // Master interface AW channel register type (output)
    // 0 to bypass, 1 for simple buffer, 2 for skid buffer
    parameter M_AW_REG_TYPE = {M_COUNT{2'd1}},
    // Master interface W channel register type (output)
    // 0 to bypass, 1 for simple buffer, 2 for skid buffer
    parameter M_W_REG_TYPE = {M_COUNT{2'd2}},
    // Master interface B channel register type (input)
    // 0 to bypass, 1 for simple buffer, 2 for skid buffer
    parameter M_B_REG_TYPE = {M_COUNT{2'd0}}
)
(
    input  wire                             clk,
    input  wire                             rst,

    /*
     * AXI slave interfaces
     */
    input  wire [S_COUNT*S_ID_WIDTH-1:0]    s_axi_awid,
    input  wire [S_COUNT*ADDR_WIDTH-1:0]    s_axi_awaddr,
    input  wire [S_COUNT*8-1:0]             s_axi_awlen,
    input  wire [S_COUNT*3-1:0]             s_axi_awsize,
    input  wire [S_COUNT*2-1:0]             s_axi_awburst,
    input  wire [S_COUNT-1:0]               s_axi_awlock,
    input  wire [S_COUNT*4-1:0]             s_axi_awcache,
    input  wire [S_COUNT*3-1:0]             s_axi_awprot,
    input  wire [S_COUNT*4-1:0]             s_axi_awqos,
    input  wire [S_COUNT*AWUSER_WIDTH-1:0]  s_axi_awuser,
    input  wire [S_COUNT-1:0]               s_axi_awvalid,
    output wire [S_COUNT-1:0]               s_axi_awready,
    input  wire [S_COUNT*DATA_WIDTH-1:0]    s_axi_wdata,
    input  wire [S_COUNT*STRB_WIDTH-1:0]    s_axi_wstrb,
    input  wire [S_COUNT-1:0]               s_axi_wlast,
    input  wire [S_COUNT*WUSER_WIDTH-1:0]   s_axi_wuser,
    input  wire [S_COUNT-1:0]               s_axi_wvalid,
    output wire [S_COUNT-1:0]               s_axi_wready,
    output wire [S_COUNT*S_ID_WIDTH-1:0]    s_axi_bid,
    output wire [S_COUNT*2-1:0]             s_axi_bresp,
    output wire [S_COUNT*BUSER_WIDTH-1:0]   s_axi_buser,
    output wire [S_COUNT-1:0]               s_axi_bvalid,
    input  wire [S_COUNT-1:0]               s_axi_bready,

    /*
     * AXI master interfaces
     */
    output wire [M_COUNT*M_ID_WIDTH-1:0]    m_axi_awid,
    output wire [M_COUNT*ADDR_WIDTH-1:0]    m_axi_awaddr,
    output wire [M_COUNT*8-1:0]             m_axi_awlen,
    output wire [M_COUNT*3-1:0]             m_axi_awsize,
    output wire [M_COUNT*2-1:0]             m_axi_awburst,
    output wire [M_COUNT-1:0]               m_axi_awlock,
    output wire [M_COUNT*4-1:0]             m_axi_awcache,
    output wire [M_COUNT*3-1:0]             m_axi_awprot,
    output wire [M_COUNT*4-1:0]             m_axi_awqos,
    output wire [M_COUNT*4-1:0]             m_axi_awregion,
    output wire [M_COUNT*AWUSER_WIDTH-1:0]  m_axi_awuser,
    output wire [M_COUNT-1:0]               m_axi_awvalid,
    input  wire [M_COUNT-1:0]               m_axi_awready,
    output wire [M_COUNT*DATA_WIDTH-1:0]    m_axi_wdata,
    output wire [M_COUNT*STRB_WIDTH-1:0]    m_axi_wstrb,
    output wire [M_COUNT-1:0]               m_axi_wlast,
    output wire [M_COUNT*WUSER_WIDTH-1:0]   m_axi_wuser,
    output wire [M_COUNT-1:0]               m_axi_wvalid,
    input  wire [M_COUNT-1:0]               m_axi_wready,
    input  wire [M_COUNT*M_ID_WIDTH-1:0]    m_axi_bid,
    input  wire [M_COUNT*2-1:0]             m_axi_bresp,
    input  wire [M_COUNT*BUSER_WIDTH-1:0]   m_axi_buser,
    input  wire [M_COUNT-1:0]               m_axi_bvalid,
    output wire [M_COUNT-1:0]               m_axi_bready
);

parameter CL_S_COUNT = $clog2(S_COUNT);
parameter CL_M_COUNT = $clog2(M_COUNT);
parameter M_COUNT_P1 = M_COUNT+1;
parameter CL_M_COUNT_P1 = $clog2(M_COUNT_P1);

// Keep response IDs, payload and sidebands together through the switch.
localparam RespWidth = 2 + BUSER_WIDTH;
localparam WriteWidth = 1 + DATA_WIDTH + STRB_WIDTH + WUSER_WIDTH;

wire [M_COUNT*(M_ID_WIDTH+RespWidth)-1:0] responses;
wire [S_COUNT*(S_ID_WIDTH+RespWidth)-1:0] replies;
wire [S_COUNT*WriteWidth-1:0] writes;
wire [M_COUNT*WriteWidth-1:0] data;

genvar m, n;
generate
    for (m = 0; m < S_COUNT; m = m + 1) begin : s_ifaces
        assign writes[m*WriteWidth +: WriteWidth] = {
            s_axi_wlast[m], s_axi_wdata[m*DATA_WIDTH +: DATA_WIDTH],
            s_axi_wstrb[m*STRB_WIDTH +: STRB_WIDTH],
            s_axi_wuser[m*WUSER_WIDTH +: WUSER_WIDTH]
        };
        wire [BUSER_WIDTH-1:0] buser;
        assign s_axi_buser[m*BUSER_WIDTH +: BUSER_WIDTH] = BUSER_ENABLE != 0 ? buser : 0;
        assign {
            s_axi_bid[m*S_ID_WIDTH +: S_ID_WIDTH], s_axi_bresp[m*2 +: 2], buser
        } = replies[m*(S_ID_WIDTH+RespWidth) +: S_ID_WIDTH+RespWidth];
    end

    for (n = 0; n < M_COUNT; n = n + 1) begin : m_ifaces
        wire [WUSER_WIDTH-1:0] wuser;
        assign m_axi_wuser[n*WUSER_WIDTH +: WUSER_WIDTH] = WUSER_ENABLE != 0 ? wuser : 0;
        assign {
            m_axi_wlast[n], m_axi_wdata[n*DATA_WIDTH +: DATA_WIDTH],
            m_axi_wstrb[n*STRB_WIDTH +: STRB_WIDTH], wuser
        } = data[n*WriteWidth +: WriteWidth];
        assign responses[n*(M_ID_WIDTH+RespWidth) +: M_ID_WIDTH+RespWidth] = {
            m_axi_bid[n*M_ID_WIDTH +: M_ID_WIDTH], m_axi_bresp[n*2 +: 2],
            m_axi_buser[n*BUSER_WIDTH +: BUSER_WIDTH]
        };
    end
endgenerate

tapa_axi_crossbar_path #(
    .WRITE(1), .S_COUNT(S_COUNT), .M_COUNT(M_COUNT), .ADDR_WIDTH(ADDR_WIDTH),
    .S_ID_WIDTH(S_ID_WIDTH), .M_ID_WIDTH(M_ID_WIDTH), .USER_WIDTH(BUSER_WIDTH),
    .S_THREADS(S_THREADS), .S_ACCEPT(S_ACCEPT), .M_REGIONS(M_REGIONS),
    .M_BASE_ADDR(M_BASE_ADDR), .M_ADDR_WIDTH(M_ADDR_WIDTH), .M_CONNECT(M_CONNECT),
    .M_ISSUE(M_ISSUE), .M_SECURE(M_SECURE),
    .S_A_REG_TYPE(S_AW_REG_TYPE), .M_A_REG_TYPE(M_AW_REG_TYPE),
    .S_R_REG_TYPE(S_B_REG_TYPE), .M_R_REG_TYPE(M_B_REG_TYPE),
    .S_W_REG_TYPE(S_W_REG_TYPE), .M_W_REG_TYPE(M_W_REG_TYPE),
    .CL_S_COUNT(CL_S_COUNT), .CL_M_COUNT(CL_M_COUNT),
    .M_COUNT_P1(M_COUNT_P1), .CL_M_COUNT_P1(CL_M_COUNT_P1),
    .AUSER_WIDTH(AWUSER_WIDTH), .AUSER_ENABLE(AWUSER_ENABLE),
    .RespWidth(RespWidth), .WriteWidth(WriteWidth)
) path (
    .clk(clk), .rst(rst),
    .s_aid(s_axi_awid), .s_aaddr(s_axi_awaddr), .s_alen(s_axi_awlen),
    .s_asize(s_axi_awsize), .s_aburst(s_axi_awburst), .s_alock(s_axi_awlock),
    .s_acache(s_axi_awcache), .s_aprot(s_axi_awprot), .s_aqos(s_axi_awqos),
    .s_auser(s_axi_awuser), .s_avalid(s_axi_awvalid), .s_aready(s_axi_awready),
    .m_aid(m_axi_awid), .m_aaddr(m_axi_awaddr), .m_alen(m_axi_awlen),
    .m_asize(m_axi_awsize), .m_aburst(m_axi_awburst), .m_alock(m_axi_awlock),
    .m_acache(m_axi_awcache), .m_aprot(m_axi_awprot), .m_aqos(m_axi_awqos),
    .m_aregion(m_axi_awregion), .m_auser(m_axi_awuser),
    .m_avalid(m_axi_awvalid), .m_aready(m_axi_awready),
    .s_resp(replies), .s_rvalid(s_axi_bvalid), .s_rready(s_axi_bready),
    .m_resp(responses), .m_rvalid(m_axi_bvalid), .m_rready(m_axi_bready),
    .s_write(writes), .s_wvalid(s_axi_wvalid), .s_wready(s_axi_wready),
    .m_write(data), .m_wvalid(m_axi_wvalid), .m_wready(m_axi_wready)
);

endmodule

`resetall
