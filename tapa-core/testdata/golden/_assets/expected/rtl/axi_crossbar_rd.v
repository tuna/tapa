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
module axi_crossbar_rd #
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
    // Propagate aruser signal
    parameter ARUSER_ENABLE = 0,
    // Width of aruser signal
    parameter ARUSER_WIDTH = 1,
    // Propagate ruser signal
    parameter RUSER_ENABLE = 0,
    // Width of ruser signal
    parameter RUSER_WIDTH = 1,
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
    // Read connections between interfaces
    // M_COUNT concatenated fields of S_COUNT bits
    parameter M_CONNECT = {M_COUNT{{S_COUNT{1'b1}}}},
    // Number of concurrent operations for each master interface
    // M_COUNT concatenated fields of 32 bits
    parameter M_ISSUE = {M_COUNT{32'd4}},
    // Secure master (fail operations based on awprot/arprot)
    // M_COUNT bits
    parameter M_SECURE = {M_COUNT{1'b0}},
    // Slave interface AR channel register type (input)
    // 0 to bypass, 1 for simple buffer, 2 for skid buffer
    parameter S_AR_REG_TYPE = {S_COUNT{2'd0}},
    // Slave interface R channel register type (output)
    // 0 to bypass, 1 for simple buffer, 2 for skid buffer
    parameter S_R_REG_TYPE = {S_COUNT{2'd2}},
    // Master interface AR channel register type (output)
    // 0 to bypass, 1 for simple buffer, 2 for skid buffer
    parameter M_AR_REG_TYPE = {M_COUNT{2'd1}},
    // Master interface R channel register type (input)
    // 0 to bypass, 1 for simple buffer, 2 for skid buffer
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
localparam AttrWidth = 3 + 2 + 1 + 4 + ARUSER_WIDTH;
localparam AddressWidth = ADDR_WIDTH + 8 + 3 + 4 + AttrWidth;
localparam RequestWidth = S_ID_WIDTH + AddressWidth + 4;
localparam ResponseWidth = 1 + DATA_WIDTH + 2 + RUSER_WIDTH;
localparam ReplyWidth = S_ID_WIDTH + ResponseWidth;
wire [S_COUNT*RequestWidth-1:0] addresses;
wire [M_COUNT*ReplyWidth-1:0] replies;

wire [S_COUNT*M_COUNT-1:0] ar_valid;
wire [M_COUNT*S_COUNT-1:0] ar_ready;
wire [M_COUNT*S_COUNT-1:0] r_valid;
wire [S_COUNT*M_COUNT-1:0] r_ready;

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
            .REG_TYPE(S_AR_REG_TYPE[m*2 +: 2])
        ) ar_reg (
            .clk(clk),
            .rst(rst),
            .s_data({s_axi_arid[m*S_ID_WIDTH +: S_ID_WIDTH],
                     s_axi_araddr[m*ADDR_WIDTH +: ADDR_WIDTH],
                     s_axi_arlen[m*8 +: 8], s_axi_arprot[m*3 +: 3],
                     s_axi_arqos[m*4 +: 4], s_axi_arsize[m*3 +: 3],
                     s_axi_arburst[m*2 +: 2], s_axi_arlock[m],
                     s_axi_arcache[m*4 +: 4],
                     s_axi_aruser[m*ARUSER_WIDTH +: ARUSER_WIDTH]}),
            .s_valid(s_axi_arvalid[m]),
            .s_ready(s_axi_arready[m]),
            .m_data({id, addr, len, prot, qos, attributes}),
            .m_valid(address_valid),
            .m_ready(address_ready)
        );

        // Address decode and admission control
        wire [CL_M_COUNT-1:0] a_select;

        wire m_axi_avalid;
        wire m_axi_aready;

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
            .WC_OUTPUT(0)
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
            .m_wc_select(),
            .m_wc_decerr(),
            .m_wc_valid(),
            .m_wc_ready(1'b1),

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

        assign ar_valid[m*M_COUNT +: M_COUNT] = {{(M_COUNT-1){1'b0}}, m_axi_avalid} << a_select;
        assign m_axi_aready = ar_ready[a_select*S_COUNT+m];

        // A failed read still returns ARLEN+1 beats with the original ID.
        reg [S_ID_WIDTH-1:0] error_id = 0;
        reg [7:0] error_len = 1;  // RLAST starts low
        wire error_last = error_len == 0;
        reg error_valid = 1'b0;
        wire error_ready;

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

        // read response arbitration
        wire [M_COUNT_P1-1:0] r_request;
        wire [M_COUNT_P1-1:0] r_acknowledge;
        wire [M_COUNT_P1-1:0] r_grant;
        wire r_grant_valid;
        wire [CL_M_COUNT_P1-1:0] r_grant_encoded;

        arbiter #(
            .PORTS(M_COUNT_P1),
            .ARB_TYPE_ROUND_ROBIN(1),
            .ARB_BLOCK(1),
            .ARB_BLOCK_ACK(1),
            .ARB_LSB_HIGH_PRIORITY(1)
        )
        r_arb_inst (
            .clk(clk),
            .rst(rst),
            .request(r_request),
            .acknowledge(r_acknowledge),
            .grant(r_grant),
            .grant_valid(r_grant_valid),
            .grant_encoded(r_grant_encoded)
        );

        wire [M_COUNT_P1-1:0] r_routed_valid;
        assign r_routed_valid[M_COUNT] = error_valid;
        for (n = 0; n < M_COUNT; n = n + 1) begin
            assign r_routed_valid[n] = r_valid[n*S_COUNT+m];
        end

        // The last choice supplies the local decode error.
        wire [M_COUNT_P1*ReplyWidth-1:0] choices = {
            error_id, error_last, {DATA_WIDTH{1'b0}}, 2'b11, {RUSER_WIDTH{1'b0}}, replies
        };
        wire [ReplyWidth-1:0] reply = choices[r_grant_encoded*ReplyWidth +: ReplyWidth];
        assign s_cpl_id = reply[ReplyWidth-1 -: S_ID_WIDTH];
        wire last = reply[ResponseWidth-1];
        wire reply_valid = r_grant_valid && r_routed_valid[r_grant_encoded];
        wire reply_ready;

        assign r_ready[m*M_COUNT +: M_COUNT] =
            {{(M_COUNT-1){1'b0}}, r_grant_valid && reply_ready} << r_grant_encoded;
        assign error_ready = r_grant_valid && reply_ready &&
                             r_grant_encoded == ErrorIndex[CL_M_COUNT_P1-1:0];

        assign s_cpl_valid = reply_valid && reply_ready && last;

        // An interleaved beat may be for another input. Two memories
        // can each be waiting on the other's grant. Let a waiting beat
        // take an idle grant, but never switch away from a stalled beat.
        assign r_request = r_routed_valid & ~r_grant;
        wire switch_source = !reply_valid && |r_request;
        assign r_acknowledge = r_grant & {M_COUNT_P1{s_cpl_valid || switch_source}};

        wire [RUSER_WIDTH-1:0] ruser;
        assign s_axi_ruser[m*RUSER_WIDTH +: RUSER_WIDTH] = RUSER_ENABLE != 0 ? ruser : 0;
        tapa_axi_register_channel #(
            .WIDTH(ReplyWidth),
            .REG_TYPE(S_R_REG_TYPE[m*2 +: 2])
        ) r_reg (
            .clk(clk),
            .rst(rst),
            .s_data(reply),
            .s_valid(reply_valid),
            .s_ready(reply_ready),
            .m_data({s_axi_rid[m*S_ID_WIDTH +: S_ID_WIDTH], s_axi_rlast[m],
                     s_axi_rdata[m*DATA_WIDTH +: DATA_WIDTH],
                     s_axi_rresp[m*2 +: 2], ruser}),
            .m_valid(s_axi_rvalid[m]),
            .m_ready(s_axi_rready[m])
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
        wire address_valid = ar_valid[a_grant_encoded*M_COUNT+n] && a_grant_valid;
        wire address_ready;

        assign ar_ready[n*S_COUNT +: S_COUNT] =
            {{(S_COUNT-1){1'b0}}, a_grant_valid && address_ready} << a_grant_encoded;

        for (m = 0; m < S_COUNT; m = m + 1) begin
            assign a_request[m] = ar_valid[m*M_COUNT+n] && !a_grant[m] && !trans_limit;
            assign a_acknowledge[m] = a_grant[m] && ar_valid[m*M_COUNT+n] && address_ready;
        end

        assign trans_start = address_valid && address_ready;

        wire [ARUSER_WIDTH-1:0] aruser;
        assign m_axi_aruser[n*ARUSER_WIDTH +: ARUSER_WIDTH] = ARUSER_ENABLE != 0 ? aruser : 0;
        tapa_axi_register_channel #(
            .WIDTH(M_ID_WIDTH + AddressWidth + 4),
            .REG_TYPE(M_AR_REG_TYPE[n*2 +: 2])
        ) ar_reg (
            .clk(clk),
            .rst(rst),
            .s_data({routed_id, address}),
            .s_valid(address_valid),
            .s_ready(address_ready),
            .m_data({m_axi_arid[n*M_ID_WIDTH +: M_ID_WIDTH],
                     m_axi_araddr[n*ADDR_WIDTH +: ADDR_WIDTH],
                     m_axi_arlen[n*8 +: 8], m_axi_arprot[n*3 +: 3],
                     m_axi_arqos[n*4 +: 4], m_axi_arregion[n*4 +: 4],
                     m_axi_arsize[n*3 +: 3], m_axi_arburst[n*2 +: 2],
                     m_axi_arlock[n], m_axi_arcache[n*4 +: 4], aruser}),
            .m_valid(m_axi_arvalid[n]),
            .m_ready(m_axi_arready[n])
        );

        wire [M_ID_WIDTH-1:0] response_id;
        wire [ResponseWidth-1:0] response;
        wire response_valid, response_ready;
        wire [SourceWidth+M_ID_WIDTH-1:0] route = {{SourceWidth{1'b0}}, response_id};
        wire [SourceWidth-1:0] source = route[S_ID_WIDTH +: SourceWidth];
        assign replies[n*ReplyWidth +: ReplyWidth] = {response_id[S_ID_WIDTH-1:0], response};
        assign r_valid[n*S_COUNT +: S_COUNT] = {{(S_COUNT-1){1'b0}}, response_valid} << source;
        assign response_ready = r_ready[source*M_COUNT+n];
        assign trans_complete = response_valid && response_ready && response[ResponseWidth-1];

        tapa_axi_register_channel #(
            .WIDTH(M_ID_WIDTH + ResponseWidth),
            .REG_TYPE(M_R_REG_TYPE[n*2 +: 2])
        ) r_reg (
            .clk(clk),
            .rst(rst),
            .s_data({m_axi_rid[n*M_ID_WIDTH +: M_ID_WIDTH], m_axi_rlast[n],
                     m_axi_rdata[n*DATA_WIDTH +: DATA_WIDTH],
                     m_axi_rresp[n*2 +: 2],
                     m_axi_ruser[n*RUSER_WIDTH +: RUSER_WIDTH]}),
            .s_valid(m_axi_rvalid[n]),
            .s_ready(m_axi_rready[n]),
            .m_data({response_id, response}),
            .m_valid(response_valid),
            .m_ready(response_ready)
        );
    end // m_ifaces

endgenerate

endmodule

`resetall
