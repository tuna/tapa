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

// A single direction of the crossbar. Address and return traffic use
// the same path for reads and writes. Only writes also carry W beats.
module tapa_axi_crossbar_path #(
    parameter WRITE = 0, S_COUNT = 4, M_COUNT = 4,
    parameter ADDR_WIDTH = 32, S_ID_WIDTH = 8, M_ID_WIDTH = 10, USER_WIDTH = 1,
    parameter S_THREADS = {S_COUNT{32'd2}}, S_ACCEPT = {S_COUNT{32'd16}},
    parameter M_REGIONS = 1, M_BASE_ADDR = 0, M_ADDR_WIDTH = {M_COUNT{32'd24}},
    parameter M_CONNECT = {M_COUNT*S_COUNT{1'b1}}, M_ISSUE = {M_COUNT{32'd4}}, M_SECURE = 0,
    parameter S_A_REG_TYPE = 0, M_A_REG_TYPE = 0, S_R_REG_TYPE = 0, M_R_REG_TYPE = 0,
    parameter S_W_REG_TYPE = 0, M_W_REG_TYPE = 0,
    parameter CL_S_COUNT = $clog2(S_COUNT), CL_M_COUNT = $clog2(M_COUNT),
    parameter M_COUNT_P1 = M_COUNT+1, CL_M_COUNT_P1 = $clog2(M_COUNT_P1),
    parameter AUSER_WIDTH = 1, AUSER_ENABLE = 0, RespWidth = 36, WriteWidth = 1
) (
    input  wire clk,
    input  wire rst,
    input  wire [S_COUNT*S_ID_WIDTH-1:0]  s_aid,
    input  wire [S_COUNT*ADDR_WIDTH-1:0]  s_aaddr,
    input  wire [S_COUNT*8-1:0]           s_alen,
    input  wire [S_COUNT*3-1:0]           s_asize,
    input  wire [S_COUNT*2-1:0]           s_aburst,
    input  wire [S_COUNT-1:0]             s_alock,
    input  wire [S_COUNT*4-1:0]           s_acache,
    input  wire [S_COUNT*3-1:0]           s_aprot,
    input  wire [S_COUNT*4-1:0]           s_aqos,
    input  wire [S_COUNT*AUSER_WIDTH-1:0] s_auser,
    input  wire [S_COUNT-1:0]             s_avalid,
    output wire [S_COUNT-1:0]             s_aready,

    output wire [M_COUNT*M_ID_WIDTH-1:0]  m_aid,
    output wire [M_COUNT*ADDR_WIDTH-1:0]  m_aaddr,
    output wire [M_COUNT*8-1:0]           m_alen,
    output wire [M_COUNT*3-1:0]           m_asize,
    output wire [M_COUNT*2-1:0]           m_aburst,
    output wire [M_COUNT-1:0]             m_alock,
    output wire [M_COUNT*4-1:0]           m_acache,
    output wire [M_COUNT*3-1:0]           m_aprot,
    output wire [M_COUNT*4-1:0]           m_aqos,
    output wire [M_COUNT*4-1:0]           m_aregion,
    output wire [M_COUNT*AUSER_WIDTH-1:0] m_auser,
    output wire [M_COUNT-1:0]             m_avalid,
    input  wire [M_COUNT-1:0]             m_aready,

    input  wire [M_COUNT*(M_ID_WIDTH+RespWidth)-1:0] m_resp,
    input  wire [M_COUNT-1:0] m_rvalid,
    output wire [M_COUNT-1:0] m_rready,
    output wire [S_COUNT*(S_ID_WIDTH+RespWidth)-1:0] s_resp,
    output wire [S_COUNT-1:0] s_rvalid,
    input  wire [S_COUNT-1:0] s_rready,

    input  wire [S_COUNT*WriteWidth-1:0] s_write,
    input  wire [S_COUNT-1:0] s_wvalid,
    output wire [S_COUNT-1:0] s_wready,
    output wire [M_COUNT*WriteWidth-1:0] m_write,
    output wire [M_COUNT-1:0] m_wvalid,
    input  wire [M_COUNT-1:0] m_wready
);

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

// Decoding adds REGION. Return routing strips the source tag from ID.
localparam AttrWidth = 3 + 2 + 1 + 4 + AUSER_WIDTH;
localparam AddrWidth = S_ID_WIDTH + ADDR_WIDTH + 8 + 3 + 4 + AttrWidth;
localparam RoutedWidth = M_ID_WIDTH + AddrWidth - S_ID_WIDTH + 4;
localparam RequestWidth = AddrWidth + 4;
localparam ReplyWidth = S_ID_WIDTH + RespWidth;
localparam ReturnWidth = M_ID_WIDTH + RespWidth;
wire [S_COUNT*RequestWidth-1:0] addresses;
wire [M_COUNT*ReplyWidth-1:0] replies;
wire [M_COUNT-1:0] response_valids;
wire [S_COUNT*WriteWidth-1:0] writes;
wire [S_COUNT*M_COUNT-1:0] a_valid, a_ready, r_valid, r_ready, w_valid, w_ready;

genvar m, n;
generate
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
            .WIDTH(AddrWidth), .REG_TYPE(S_A_REG_TYPE[m*2 +: 2])
        ) a_reg (
            .clk(clk), .rst(rst),
            .s_data({s_aid[m*S_ID_WIDTH +: S_ID_WIDTH], s_aaddr[m*ADDR_WIDTH +: ADDR_WIDTH],
                     s_alen[m*8 +: 8], s_aprot[m*3 +: 3], s_aqos[m*4 +: 4],
                     s_asize[m*3 +: 3], s_aburst[m*2 +: 2], s_alock[m],
                     s_acache[m*4 +: 4], s_auser[m*AUSER_WIDTH +: AUSER_WIDTH]}),
            .s_valid(s_avalid[m]), .s_ready(s_aready[m]),
            .m_data({id, addr, len, prot, qos, attributes}),
            .m_valid(address_valid), .m_ready(address_ready)
        );

        wire [CL_M_COUNT-1:0] a_select, m_wc_select;
        wire m_axi_avalid, m_axi_aready;
        wire m_wc_decerr, m_wc_valid, m_wc_ready;
        wire m_rc_valid, m_rc_ready;
        wire [S_ID_WIDTH-1:0] s_cpl_id;
        wire s_cpl_valid;

        axi_crossbar_addr #(
            .S(m), .S_COUNT(S_COUNT), .M_COUNT(M_COUNT),
            .ADDR_WIDTH(ADDR_WIDTH), .ID_WIDTH(S_ID_WIDTH),
            .S_THREADS(S_THREADS[m*32 +: 32]), .S_ACCEPT(S_ACCEPT[m*32 +: 32]),
            .M_REGIONS(M_REGIONS), .M_BASE_ADDR(M_BASE_ADDR), .M_ADDR_WIDTH(M_ADDR_WIDTH),
            .M_CONNECT(M_CONNECT), .M_SECURE(M_SECURE), .WC_OUTPUT(WRITE)
        ) addr_inst (
            .clk(clk), .rst(rst),
            .s_axi_aid(id), .s_axi_aaddr(addr), .s_axi_aprot(prot), .s_axi_aqos(qos),
            .s_axi_avalid(address_valid), .s_axi_aready(address_ready),
            .m_axi_aregion(region), .m_select(a_select),
            .m_axi_avalid(m_axi_avalid), .m_axi_aready(m_axi_aready),
            .m_wc_select(m_wc_select), .m_wc_decerr(m_wc_decerr),
            .m_wc_valid(m_wc_valid), .m_wc_ready(m_wc_ready),
            .m_rc_decerr(), .m_rc_valid(m_rc_valid), .m_rc_ready(m_rc_ready),
            .s_cpl_id(s_cpl_id), .s_cpl_valid(s_cpl_valid)
        );

        assign a_valid[m*M_COUNT +: M_COUNT] = {{(M_COUNT-1){1'b0}}, m_axi_avalid} << a_select;
        assign m_axi_aready = a_ready[a_select*S_COUNT+m];

        // The last choice supplies the local decode error.
        reg [S_ID_WIDTH-1:0] error_id = 0;
        reg error_valid = 1'b0;
        wire error_ready;
        wire [ReplyWidth-1:0] error;
        if (WRITE != 0) begin : write
            wire write_valid, write_ready;
            wire [WriteWidth-1:0] beat;
            assign writes[m*WriteWidth +: WriteWidth] = beat;
            tapa_axi_register_channel #(
                .WIDTH(WriteWidth), .REG_TYPE(S_W_REG_TYPE[m*2 +: 2])
            ) w_reg (
                .clk(clk), .rst(rst),
                .s_data(s_write[m*WriteWidth +: WriteWidth]),
                .s_valid(s_wvalid[m]), .s_ready(s_wready[m]),
                .m_data(beat),
                .m_valid(write_valid), .m_ready(write_ready)
            );

            // Pair each write command with its data through WLAST. A decode
            // error also reserves the local B slot until the response leaves.
            reg [CL_M_COUNT-1:0] w_select_reg = 0;
            reg w_active = 1'b0;
            reg w_drop = 1'b0;
            assign error = {error_id, 2'b11, {USER_WIDTH{1'b0}}};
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
        end else begin : read
            assign m_wc_ready = 1'b1;
            assign s_wready[m] = 1'b0;
            // A failed read still returns ARLEN+1 beats with the original ID.
            reg [7:0] error_len = 1;  // RLAST starts low
            wire error_last = error_len == 0;
            assign error = {error_id, error_last, {(RespWidth-USER_WIDTH-3){1'b0}},
                            2'b11, {USER_WIDTH{1'b0}}};
            assign m_rc_ready = !error_valid;
            always @(posedge clk) begin
                if (m_rc_valid && m_rc_ready) begin
                    error_id <= id;
                    error_len <= len;
                    error_valid <= 1'b1;
                end else if (error_valid && error_ready) begin
                    if (error_len > 0)
                        error_len <= error_len - 1'b1;
                    else
                        error_valid <= 1'b0;
                end
                if (rst) error_valid <= 1'b0;
            end
        end

        wire [M_COUNT_P1-1:0] r_request, r_acknowledge, r_grant;
        wire r_grant_valid;
        wire [CL_M_COUNT_P1-1:0] r_grant_encoded;

        arbiter #(
            .PORTS(M_COUNT_P1), .ARB_TYPE_ROUND_ROBIN(1), .ARB_LSB_HIGH_PRIORITY(1),
            .ARB_BLOCK(1), .ARB_BLOCK_ACK(1)
        ) r_arb_inst (
            .clk(clk), .rst(rst),
            .request(r_request), .acknowledge(r_acknowledge),
            .grant(r_grant), .grant_valid(r_grant_valid), .grant_encoded(r_grant_encoded)
        );

        wire [M_COUNT_P1-1:0] r_routed_valid;
        assign r_routed_valid[M_COUNT] = error_valid;
        for (n = 0; n < M_COUNT; n = n + 1) begin
            assign r_routed_valid[n] = r_valid[n*S_COUNT+m];
        end

        wire [M_COUNT_P1*ReplyWidth-1:0] choices = {error, replies};
        wire [ReplyWidth-1:0] reply = choices[r_grant_encoded*ReplyWidth +: ReplyWidth];
        assign s_cpl_id = reply[ReplyWidth-1 -: S_ID_WIDTH];
        wire reply_valid, reply_ready;

        assign r_ready[m*M_COUNT +: M_COUNT] =
            {{(M_COUNT-1){1'b0}}, r_grant_valid && reply_ready} << r_grant_encoded;
        assign error_ready = r_grant_valid && reply_ready &&
                             r_grant_encoded == ErrorIndex[CL_M_COUNT_P1-1:0];

        assign r_request = r_routed_valid & ~r_grant;
        if (WRITE != 0) begin : b
            wire [M_COUNT_P1-1:0] returning = {error_valid, response_valids};
            assign reply_valid = r_grant_valid && returning[r_grant_encoded];
            assign s_cpl_valid = reply_valid && reply_ready;
            assign r_acknowledge = r_grant & r_routed_valid & {M_COUNT_P1{reply_ready}};
        end else begin : r
            // Memories can interleave beats across IDs. Let a waiting
            // beat take an idle grant, but never switch off a stalled beat.
            assign reply_valid = r_grant_valid && r_routed_valid[r_grant_encoded];
            assign s_cpl_valid = reply_valid && reply_ready && reply[RespWidth-1];
            wire switch_source = !reply_valid && |r_request;
            assign r_acknowledge = r_grant & {M_COUNT_P1{s_cpl_valid || switch_source}};
        end

        tapa_axi_register_channel #(
            .WIDTH(ReplyWidth), .REG_TYPE(S_R_REG_TYPE[m*2 +: 2])
        ) r_reg (
            .clk(clk), .rst(rst),
            .s_data(reply),
            .s_valid(reply_valid), .s_ready(reply_ready),
            .m_data(s_resp[m*ReplyWidth +: ReplyWidth]),
            .m_valid(s_rvalid[m]), .m_ready(s_rready[m])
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

        // A write holds its selected data source through WLAST.
        wire write_busy;
        wire [S_COUNT-1:0] a_request, a_acknowledge, a_grant;
        wire a_grant_valid;
        wire [CL_S_COUNT-1:0] a_grant_encoded;

        arbiter #(
            .PORTS(S_COUNT), .ARB_TYPE_ROUND_ROBIN(1), .ARB_LSB_HIGH_PRIORITY(1),
            .ARB_BLOCK(1), .ARB_BLOCK_ACK(1)
        ) a_arb_inst (
            .clk(clk), .rst(rst),
            .request(a_request), .acknowledge(a_acknowledge),
            .grant(a_grant), .grant_valid(a_grant_valid), .grant_encoded(a_grant_encoded)
        );

        // Tag the selected address with its source for response routing.
        wire [S_ID_WIDTH-1:0] id;
        wire [RoutedWidth-M_ID_WIDTH-1:0] address;
        assign {id, address} = addresses[a_grant_encoded*RequestWidth +: RequestWidth];
        wire [M_ID_WIDTH+SourceWidth-1:0] tag = {{M_ID_WIDTH{1'b0}}, a_grant_encoded};
        wire [M_ID_WIDTH+S_ID_WIDTH-1:0] padded_id = {{M_ID_WIDTH{1'b0}}, id};
        wire [M_ID_WIDTH-1:0] routed_id =
            (tag[M_ID_WIDTH-1:0] << S_ID_WIDTH) | padded_id[M_ID_WIDTH-1:0];
        wire address_valid = a_valid[a_grant_encoded*M_COUNT+n] && a_grant_valid;
        wire address_ready;

        assign a_ready[n*S_COUNT +: S_COUNT] =
            {{(S_COUNT-1){1'b0}}, a_grant_valid && address_ready} << a_grant_encoded;

        for (m = 0; m < S_COUNT; m = m + 1) begin
            assign a_request[m] = a_valid[m*M_COUNT+n] && !a_grant[m] && !trans_limit &&
                                  !write_busy;
            assign a_acknowledge[m] = a_grant[m] && a_valid[m*M_COUNT+n] && address_ready;
        end

        assign trans_start = address_valid && address_ready;

        wire [AUSER_WIDTH-1:0] auser;
        assign m_auser[n*AUSER_WIDTH +: AUSER_WIDTH] = AUSER_ENABLE != 0 ? auser : 0;
        tapa_axi_register_channel #(
            .WIDTH(RoutedWidth), .REG_TYPE(M_A_REG_TYPE[n*2 +: 2])
        ) a_reg (
            .clk(clk), .rst(rst),
            .s_data({routed_id, address}),
            .s_valid(address_valid), .s_ready(address_ready),
            .m_data({m_aid[n*M_ID_WIDTH +: M_ID_WIDTH], m_aaddr[n*ADDR_WIDTH +: ADDR_WIDTH],
                     m_alen[n*8 +: 8], m_aprot[n*3 +: 3], m_aqos[n*4 +: 4],
                     m_aregion[n*4 +: 4], m_asize[n*3 +: 3], m_aburst[n*2 +: 2],
                     m_alock[n], m_acache[n*4 +: 4], auser}),
            .m_valid(m_avalid[n]), .m_ready(m_aready[n])
        );

        if (WRITE != 0) begin : write
            reg [CL_S_COUNT-1:0] w_select_reg = 0;
            reg w_select_valid_reg = 1'b0;
            reg w_select_new_reg = 1'b0, w_select_new_next;

            wire [WriteWidth-1:0] write_data = writes[w_select_reg*WriteWidth +: WriteWidth];
            wire write_last = write_data[WriteWidth-1];
            wire write_valid = w_valid[w_select_reg*M_COUNT+n] && w_select_valid_reg;
            wire write_ready;
            assign w_ready[n*S_COUNT +: S_COUNT] =
                {{(S_COUNT-1){1'b0}}, w_select_valid_reg && write_ready} << w_select_reg;
            tapa_axi_register_channel #(
                .WIDTH(WriteWidth), .REG_TYPE(M_W_REG_TYPE[n*2 +: 2])
            ) w_reg (
                .clk(clk), .rst(rst),
                .s_data(write_data),
                .s_valid(write_valid), .s_ready(write_ready),
                .m_data(m_write[n*WriteWidth +: WriteWidth]),
                .m_valid(m_wvalid[n]), .m_ready(m_wready[n])
            );

            // A grant selects the data source once, even if the address stalls.
            wire select_write = a_grant_valid && !w_select_valid_reg && w_select_new_reg;
            reg w_select_valid_next;
            assign write_busy = w_select_valid_next;
            always @* begin
                w_select_valid_next = w_select_valid_reg && !(write_valid && write_ready && write_last);
                w_select_new_next = w_select_new_reg || !a_grant_valid || (|a_acknowledge);

                if (select_write) begin
                    w_select_valid_next = 1'b1;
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
        end else begin : read
            assign write_busy = 1'b0;
            assign m_write[n*WriteWidth +: WriteWidth] = 0;
            assign m_wvalid[n] = 1'b0;
        end

        wire [M_ID_WIDTH-1:0] response_id;
        wire [RespWidth-1:0] response;
        wire response_valid, response_ready;
        wire [SourceWidth+M_ID_WIDTH-1:0] route = {{SourceWidth{1'b0}}, response_id};
        wire [SourceWidth-1:0] source = route[S_ID_WIDTH +: SourceWidth];
        assign replies[n*ReplyWidth +: ReplyWidth] = {response_id[S_ID_WIDTH-1:0], response};
        assign r_valid[n*S_COUNT +: S_COUNT] = {{(S_COUNT-1){1'b0}}, response_valid} << source;
        assign response_ready = r_ready[source*M_COUNT+n];
        assign trans_complete = response_valid && response_ready &&
                                (WRITE != 0 || response[RespWidth-1]);
        assign response_valids[n] = response_valid;
        tapa_axi_register_channel #(
            .WIDTH(ReturnWidth), .REG_TYPE(M_R_REG_TYPE[n*2 +: 2])
        ) r_reg (
            .clk(clk), .rst(rst),
            .s_data(m_resp[n*ReturnWidth +: ReturnWidth]),
            .s_valid(m_rvalid[n]), .s_ready(m_rready[n]),
            .m_data({response_id, response}),
            .m_valid(response_valid), .m_ready(response_ready)
        );
    end // m_ifaces

endgenerate

endmodule

`resetall
