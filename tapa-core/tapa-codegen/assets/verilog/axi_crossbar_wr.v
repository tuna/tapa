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

integer i;

// check configuration
initial begin
    if (M_ID_WIDTH < S_ID_WIDTH+$clog2(S_COUNT)) begin
        $error("Error: M_ID_WIDTH must be at least $clog2(S_COUNT) larger than S_ID_WIDTH (instance %m)");
        $finish;
    end

    for (i = 0; i < M_COUNT*M_REGIONS; i = i + 1) begin
        if (M_ADDR_WIDTH[i*32 +: 32] != 0 &&
            (M_ADDR_WIDTH[i*32 +: 32] < 12 || M_ADDR_WIDTH[i*32 +: 32] > ADDR_WIDTH)) begin
            $error("Error: value out of range (instance %m)");
            $finish;
        end
    end
end

// The one-port arbiter's public [-1:0] index has two bits.
localparam SourceWidth = CL_S_COUNT > 0 ? CL_S_COUNT : 2;
localparam ErrorIndex = M_COUNT_P1 - 1;

// Each channel is registered and selected as a unit, including sidebands.
// Address decoding inserts a four-bit region. The response drops the source tag.
localparam AttrWidth = 3 + 2 + 1 + 4 + AWUSER_WIDTH;
localparam AddressWidth = ADDR_WIDTH + 8 + 3 + 4 + AttrWidth;
localparam RequestWidth = S_ID_WIDTH + AddressWidth + 4;
localparam ResponseWidth = 2 + BUSER_WIDTH;
localparam ReplyWidth = S_ID_WIDTH + ResponseWidth;
wire [S_COUNT*RequestWidth-1:0] addresses;
wire [M_COUNT*ReplyWidth-1:0] replies;
localparam WriteWidth = 1 + DATA_WIDTH + STRB_WIDTH + WUSER_WIDTH;
wire [S_COUNT*WriteWidth-1:0] writes;
wire [M_COUNT-1:0] response_valids;

wire [S_COUNT*M_COUNT-1:0] aw_valid;
wire [M_COUNT*S_COUNT-1:0] aw_ready;
wire [S_COUNT*M_COUNT-1:0] w_valid;
wire [M_COUNT*S_COUNT-1:0] w_ready;
wire [M_COUNT*S_COUNT-1:0] b_valid;
wire [S_COUNT*M_COUNT-1:0] b_ready;

generate

    genvar m, n;

    for (m = 0; m < S_COUNT; m = m + 1) begin : s_ifaces
        wire [S_ID_WIDTH-1:0] id;
        wire [ADDR_WIDTH-1:0] addr;
        wire [7:0] len;
        wire [2:0] prot;
        wire [3:0] qos, region;
        wire [AttrWidth-1:0] attributes;
        wire address_valid, address_ready;
        assign addresses[m*RequestWidth +: RequestWidth] =
            {id, addr, len, prot, qos, region, attributes};

        tapa_axi_register_channel #(
            .WIDTH(S_ID_WIDTH + AddressWidth),
            .REG_TYPE(S_AW_REG_TYPE[m*2 +: 2])
        ) aw_reg (
            .clk(clk),
            .rst(rst),
            .s_data({s_axi_awid[m*S_ID_WIDTH +: S_ID_WIDTH],
                     s_axi_awaddr[m*ADDR_WIDTH +: ADDR_WIDTH],
                     s_axi_awlen[m*8 +: 8], s_axi_awprot[m*3 +: 3],
                     s_axi_awqos[m*4 +: 4], s_axi_awsize[m*3 +: 3],
                     s_axi_awburst[m*2 +: 2], s_axi_awlock[m],
                     s_axi_awcache[m*4 +: 4],
                     s_axi_awuser[m*AWUSER_WIDTH +: AWUSER_WIDTH]}),
            .s_valid(s_axi_awvalid[m]),
            .s_ready(s_axi_awready[m]),
            .m_data({id, addr, len, prot, qos, attributes}),
            .m_valid(address_valid),
            .m_ready(address_ready)
        );

        wire write_valid, write_ready;
        wire [WriteWidth-1:0] beat;
        assign writes[m*WriteWidth +: WriteWidth] = beat;
        tapa_axi_register_channel #(
            .WIDTH(WriteWidth),
            .REG_TYPE(S_W_REG_TYPE[m*2 +: 2])
        ) w_reg (
            .clk(clk),
            .rst(rst),
            .s_data({s_axi_wlast[m], s_axi_wdata[m*DATA_WIDTH +: DATA_WIDTH],
                     s_axi_wstrb[m*STRB_WIDTH +: STRB_WIDTH],
                     s_axi_wuser[m*WUSER_WIDTH +: WUSER_WIDTH]}),
            .s_valid(s_axi_wvalid[m]),
            .s_ready(s_axi_wready[m]),
            .m_data(beat),
            .m_valid(write_valid),
            .m_ready(write_ready)
        );

        // Address decode and admission control
        wire [CL_M_COUNT-1:0] a_select;

        wire m_axi_avalid;
        wire m_axi_aready;

        wire [CL_M_COUNT-1:0] m_wc_select;
        wire m_wc_decerr;
        wire m_wc_valid;
        wire m_wc_ready;

        wire m_rc_valid;
        wire m_rc_ready;

        wire [S_ID_WIDTH-1:0] s_cpl_id;
        wire s_cpl_valid;

        axi_crossbar_addr #(
            .S(m),
            .S_COUNT(S_COUNT),
            .M_COUNT(M_COUNT),
            .ADDR_WIDTH(ADDR_WIDTH),
            .ID_WIDTH(S_ID_WIDTH),
            .S_THREADS(S_THREADS[m*32 +: 32]),
            .S_ACCEPT(S_ACCEPT[m*32 +: 32]),
            .M_REGIONS(M_REGIONS),
            .M_BASE_ADDR(M_BASE_ADDR),
            .M_ADDR_WIDTH(M_ADDR_WIDTH),
            .M_CONNECT(M_CONNECT),
            .M_SECURE(M_SECURE),
            .WC_OUTPUT(1)
        )
        addr_inst (
            .clk(clk),
            .rst(rst),

            /*
             * Address input
             */
            .s_axi_aid(id),
            .s_axi_aaddr(addr),
            .s_axi_aprot(prot),
            .s_axi_aqos(qos),
            .s_axi_avalid(address_valid),
            .s_axi_aready(address_ready),

            /*
             * Address output
             */
            .m_axi_aregion(region),
            .m_select(a_select),
            .m_axi_avalid(m_axi_avalid),
            .m_axi_aready(m_axi_aready),

            /*
             * Write command output
             */
            .m_wc_select(m_wc_select),
            .m_wc_decerr(m_wc_decerr),
            .m_wc_valid(m_wc_valid),
            .m_wc_ready(m_wc_ready),

            /*
             * Response command output
             */
            .m_rc_decerr(),
            .m_rc_valid(m_rc_valid),
            .m_rc_ready(m_rc_ready),

            /*
             * Completion input
             */
            .s_cpl_id(s_cpl_id),
            .s_cpl_valid(s_cpl_valid)
        );

        assign aw_valid[m*M_COUNT +: M_COUNT] = {{(M_COUNT-1){1'b0}}, m_axi_avalid} << a_select;
        assign m_axi_aready = aw_ready[a_select*S_COUNT+m];

        // Pair each write command with its data through WLAST. A decode
        // error also reserves the local B slot until the response leaves.
        reg [CL_M_COUNT-1:0] w_select_reg = 0;
        reg w_active = 1'b0;
        reg w_drop = 1'b0;
        reg [S_ID_WIDTH-1:0] error_id = 0;
        reg error_valid = 1'b0;
        wire error_ready;

        assign m_wc_ready = !w_active && (!m_wc_decerr || !error_valid);
        assign m_rc_ready = m_wc_ready;
        assign w_valid[m*M_COUNT +: M_COUNT] =
            {{(M_COUNT-1){1'b0}}, w_active && !w_drop && write_valid} << w_select_reg;
        assign write_ready =
            w_active && (w_drop || w_ready[w_select_reg*S_COUNT+m]);
        wire last = write_valid && write_ready && beat[WriteWidth-1];

        always @(posedge clk) begin
            if (rst) begin
                w_active <= 1'b0;
                error_valid <= 1'b0;
            end else begin
                if (m_wc_valid && m_wc_ready) begin
                    w_select_reg <= m_wc_select;
                    w_drop <= m_wc_decerr;
                    w_active <= 1'b1;
                end else if (last) begin
                    w_active <= 1'b0;
                end

                if (m_rc_valid && m_rc_ready)
                    error_id <= id;

                if (last && w_drop)
                    error_valid <= 1'b1;
                else if (error_ready)
                    error_valid <= 1'b0;
            end
        end

        // write response arbitration
        wire [M_COUNT_P1-1:0] b_request;
        wire [M_COUNT_P1-1:0] b_acknowledge;
        wire [M_COUNT_P1-1:0] b_grant;
        wire b_grant_valid;
        wire [CL_M_COUNT_P1-1:0] b_grant_encoded;

        arbiter #(
            .PORTS(M_COUNT_P1),
            .ARB_TYPE_ROUND_ROBIN(1),
            .ARB_BLOCK(1),
            .ARB_BLOCK_ACK(1),
            .ARB_LSB_HIGH_PRIORITY(1)
        )
        b_arb_inst (
            .clk(clk),
            .rst(rst),
            .request(b_request),
            .acknowledge(b_acknowledge),
            .grant(b_grant),
            .grant_valid(b_grant_valid),
            .grant_encoded(b_grant_encoded)
        );

        // The last choice supplies the local decode error.
        wire [M_COUNT_P1*ReplyWidth-1:0] choices = {
            error_id, 2'b11, {BUSER_WIDTH{1'b0}}, replies
        };
        wire [ReplyWidth-1:0] reply = choices[b_grant_encoded*ReplyWidth +: ReplyWidth];
        assign s_cpl_id = reply[ReplyWidth-1 -: S_ID_WIDTH];
        wire [M_COUNT_P1-1:0] b_routed_valid;
        assign b_routed_valid[M_COUNT] = error_valid;
        for (n = 0; n < M_COUNT; n = n + 1) begin
            assign b_routed_valid[n] = b_valid[n*S_COUNT+m];
        end
        wire [M_COUNT_P1-1:0] returning = {error_valid, response_valids};
        wire reply_valid = b_grant_valid && returning[b_grant_encoded];
        wire reply_ready;

        assign b_ready[m*M_COUNT +: M_COUNT] =
            {{(M_COUNT-1){1'b0}}, b_grant_valid && reply_ready} << b_grant_encoded;
        assign error_ready = b_grant_valid && reply_ready &&
                             b_grant_encoded == ErrorIndex[CL_M_COUNT_P1-1:0];

        assign b_request = b_routed_valid & ~b_grant;
        assign b_acknowledge = b_grant & b_routed_valid & {M_COUNT_P1{reply_ready}};

        assign s_cpl_valid = reply_valid && reply_ready;

        wire [BUSER_WIDTH-1:0] buser;
        assign s_axi_buser[m*BUSER_WIDTH +: BUSER_WIDTH] = BUSER_ENABLE != 0 ? buser : 0;
        tapa_axi_register_channel #(
            .WIDTH(ReplyWidth),
            .REG_TYPE(S_B_REG_TYPE[m*2 +: 2])
        ) b_reg (
            .clk(clk),
            .rst(rst),
            .s_data(reply),
            .s_valid(reply_valid),
            .s_ready(reply_ready),
            .m_data({s_axi_bid[m*S_ID_WIDTH +: S_ID_WIDTH], s_axi_bresp[m*2 +: 2], buser}),
            .m_valid(s_axi_bvalid[m]),
            .m_ready(s_axi_bready[m])
        );
    end // s_ifaces

    for (n = 0; n < M_COUNT; n = n + 1) begin : m_ifaces
        // in-flight transaction count
        wire trans_start;
        wire trans_complete;
        localparam Limit = M_ISSUE[n*32 +: 32];
        localparam Width = Limit > 0 ? $clog2({1'b0, Limit} + 1'b1) : 1;
        // A grant chosen now issues next cycle. Reserve this cycle's
        // address first, reusing a slot if a response also retires.
        localparam [Width-1:0] Capacity = Limit[Width-1:0];
        reg [Width-1:0] available = Capacity;
        wire trans_limit = !trans_complete && available <= {{(Width-1){1'b0}}, trans_start};

        always @(posedge clk) begin
            if (rst)
                available <= Capacity;
            else if (trans_start != trans_complete)
                available <= available + {{(Width-1){trans_start}}, 1'b1};
        end

        // address arbitration
        reg [CL_S_COUNT-1:0] w_select_reg = 0;
        reg w_select_valid_reg = 1'b0, w_select_valid_next;
        reg w_select_new_reg = 1'b0, w_select_new_next;

        wire [S_COUNT-1:0] a_request;
        wire [S_COUNT-1:0] a_acknowledge;
        wire [S_COUNT-1:0] a_grant;
        wire a_grant_valid;
        wire [CL_S_COUNT-1:0] a_grant_encoded;

        arbiter #(
            .PORTS(S_COUNT),
            .ARB_TYPE_ROUND_ROBIN(1),
            .ARB_BLOCK(1),
            .ARB_BLOCK_ACK(1),
            .ARB_LSB_HIGH_PRIORITY(1)
        )
        a_arb_inst (
            .clk(clk),
            .rst(rst),
            .request(a_request),
            .acknowledge(a_acknowledge),
            .grant(a_grant),
            .grant_valid(a_grant_valid),
            .grant_encoded(a_grant_encoded)
        );

        // Tag the selected address with its source for response routing.
        wire [S_ID_WIDTH-1:0] id;
        wire [AddressWidth+4-1:0] address;
        assign {id, address} = addresses[a_grant_encoded*RequestWidth +: RequestWidth];
        wire [M_ID_WIDTH+SourceWidth-1:0] tag = {{M_ID_WIDTH{1'b0}}, a_grant_encoded};
        wire [M_ID_WIDTH+S_ID_WIDTH-1:0] padded_id = {{M_ID_WIDTH{1'b0}}, id};
        wire [M_ID_WIDTH-1:0] routed_id =
            (tag[M_ID_WIDTH-1:0] << S_ID_WIDTH) | padded_id[M_ID_WIDTH-1:0];
        wire address_valid = aw_valid[a_grant_encoded*M_COUNT+n] && a_grant_valid;
        wire address_ready;

        assign aw_ready[n*S_COUNT +: S_COUNT] =
            {{(S_COUNT-1){1'b0}}, a_grant_valid && address_ready} << a_grant_encoded;

        for (m = 0; m < S_COUNT; m = m + 1) begin
            assign a_request[m] = aw_valid[m*M_COUNT+n] && !a_grant[m] && !trans_limit &&
                                  !w_select_valid_next;
            assign a_acknowledge[m] = a_grant[m] && aw_valid[m*M_COUNT+n] && address_ready;
        end

        assign trans_start = address_valid && address_ready;

        wire [AWUSER_WIDTH-1:0] awuser;
        assign m_axi_awuser[n*AWUSER_WIDTH +: AWUSER_WIDTH] = AWUSER_ENABLE != 0 ? awuser : 0;
        tapa_axi_register_channel #(
            .WIDTH(M_ID_WIDTH + AddressWidth + 4),
            .REG_TYPE(M_AW_REG_TYPE[n*2 +: 2])
        ) aw_reg (
            .clk(clk),
            .rst(rst),
            .s_data({routed_id, address}),
            .s_valid(address_valid),
            .s_ready(address_ready),
            .m_data({m_axi_awid[n*M_ID_WIDTH +: M_ID_WIDTH],
                     m_axi_awaddr[n*ADDR_WIDTH +: ADDR_WIDTH],
                     m_axi_awlen[n*8 +: 8], m_axi_awprot[n*3 +: 3],
                     m_axi_awqos[n*4 +: 4], m_axi_awregion[n*4 +: 4],
                     m_axi_awsize[n*3 +: 3], m_axi_awburst[n*2 +: 2],
                     m_axi_awlock[n], m_axi_awcache[n*4 +: 4], awuser}),
            .m_valid(m_axi_awvalid[n]),
            .m_ready(m_axi_awready[n])
        );

        wire [WriteWidth-1:0] write_data = writes[w_select_reg*WriteWidth +: WriteWidth];
        wire write_last = write_data[WriteWidth-1];
        wire write_valid = w_valid[w_select_reg*M_COUNT+n] && w_select_valid_reg;
        wire write_ready;
        assign w_ready[n*S_COUNT +: S_COUNT] =
            {{(S_COUNT-1){1'b0}}, w_select_valid_reg && write_ready} << w_select_reg;

        wire [WUSER_WIDTH-1:0] wuser;
        assign m_axi_wuser[n*WUSER_WIDTH +: WUSER_WIDTH] = WUSER_ENABLE != 0 ? wuser : 0;
        tapa_axi_register_channel #(
            .WIDTH(WriteWidth),
            .REG_TYPE(M_W_REG_TYPE[n*2 +: 2])
        ) w_reg (
            .clk(clk),
            .rst(rst),
            .s_data(write_data),
            .s_valid(write_valid),
            .s_ready(write_ready),
            .m_data({m_axi_wlast[n], m_axi_wdata[n*DATA_WIDTH +: DATA_WIDTH],
                     m_axi_wstrb[n*STRB_WIDTH +: STRB_WIDTH], wuser}),
            .m_valid(m_axi_wvalid[n]),
            .m_ready(m_axi_wready[n])
        );

        // A grant selects the data source once, even if the address stalls.
        wire select_write = a_grant_valid && !w_select_valid_reg && w_select_new_reg;
        always @* begin
            w_select_valid_next = w_select_valid_reg && !(write_valid && write_ready && write_last);
            w_select_new_next = w_select_new_reg || !a_grant_valid || (|a_acknowledge);

            if (select_write) begin
                w_select_valid_next = a_grant_valid;
                w_select_new_next = 1'b0;
            end
        end

        always @(posedge clk) begin
            if (rst) begin
                w_select_valid_reg <= 1'b0;
                w_select_new_reg <= 1'b1;
            end else begin
                w_select_valid_reg <= w_select_valid_next;
                w_select_new_reg <= w_select_new_next;
            end

            if (select_write)
                w_select_reg <= a_grant_encoded;
        end

        wire [M_ID_WIDTH-1:0] response_id;
        wire [ResponseWidth-1:0] response;
        wire response_valid, response_ready;
        wire [SourceWidth+M_ID_WIDTH-1:0] route = {{SourceWidth{1'b0}}, response_id};
        wire [SourceWidth-1:0] source = route[S_ID_WIDTH +: SourceWidth];
        assign replies[n*ReplyWidth +: ReplyWidth] = {response_id[S_ID_WIDTH-1:0], response};
        assign b_valid[n*S_COUNT +: S_COUNT] = {{(S_COUNT-1){1'b0}}, response_valid} << source;
        assign response_ready = b_ready[source*M_COUNT+n];
        assign trans_complete = response_valid && response_ready;

        assign response_valids[n] = response_valid;
        tapa_axi_register_channel #(
            .WIDTH(M_ID_WIDTH + ResponseWidth),
            .REG_TYPE(M_B_REG_TYPE[n*2 +: 2])
        ) b_reg (
            .clk(clk),
            .rst(rst),
            .s_data({m_axi_bid[n*M_ID_WIDTH +: M_ID_WIDTH], m_axi_bresp[n*2 +: 2],
                     m_axi_buser[n*BUSER_WIDTH +: BUSER_WIDTH]}),
            .s_valid(m_axi_bvalid[n]),
            .s_ready(m_axi_bready[n]),
            .m_data({response_id, response}),
            .m_valid(response_valid),
            .m_ready(response_ready)
        );
    end // m_ifaces

endgenerate

endmodule

`resetall
