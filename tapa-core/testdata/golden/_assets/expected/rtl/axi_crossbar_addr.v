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
 * AXI4 crossbar address decode and admission control
 */
module axi_crossbar_addr #
(
    // Slave interface index
    parameter S = 0,
    // Number of AXI inputs (slave interfaces)
    parameter S_COUNT = 4,
    // Number of AXI outputs (master interfaces)
    parameter M_COUNT = 4,
    // Width of address bus in bits
    parameter ADDR_WIDTH = 32,
    // ID field width
    parameter ID_WIDTH = 8,
    // Number of concurrent unique IDs
    parameter S_THREADS = 32'd2,
    // Number of concurrent operations
    parameter S_ACCEPT = 32'd16,
    // Number of regions per master interface
    parameter M_REGIONS = 1,
    // Master interface base addresses
    // M_COUNT concatenated fields of M_REGIONS concatenated fields of ADDR_WIDTH bits
    // set to zero for default addressing based on M_ADDR_WIDTH
    parameter M_BASE_ADDR = 0,
    // Master interface address widths
    // M_COUNT concatenated fields of M_REGIONS concatenated fields of 32 bits
    parameter M_ADDR_WIDTH = {M_COUNT{{M_REGIONS{32'd24}}}},
    // Connections between interfaces
    // M_COUNT concatenated fields of S_COUNT bits
    parameter M_CONNECT = {M_COUNT{{S_COUNT{1'b1}}}},
    // Secure master (fail operations based on awprot/arprot)
    // M_COUNT bits
    parameter M_SECURE = {M_COUNT{1'b0}},
    // Enable write command output
    parameter WC_OUTPUT = 0
)
(
    input  wire                       clk,
    input  wire                       rst,

    /*
     * Address input
     */
    input  wire [ID_WIDTH-1:0]        s_axi_aid,
    input  wire [ADDR_WIDTH-1:0]      s_axi_aaddr,
    input  wire [2:0]                 s_axi_aprot,
    input  wire [3:0]                 s_axi_aqos,
    input  wire                       s_axi_avalid,
    output reg                        s_axi_aready = 0,

    /*
     * Address output
     */
    output reg  [3:0]                 m_axi_aregion = 0,
    output wire [$clog2(M_COUNT)-1:0] m_select,
    output reg                        m_axi_avalid = 0,
    input  wire                       m_axi_aready,

    /*
     * Write command output
     */
    output wire [$clog2(M_COUNT)-1:0] m_wc_select,
    output wire                       m_wc_decerr,
    output reg                        m_wc_valid = 0,
    input  wire                       m_wc_ready,

    /*
     * Reply command output
     */
    output wire                       m_rc_decerr,
    output reg                        m_rc_valid = 0,
    input  wire                       m_rc_ready,

    /*
     * Completion input
     */
    input  wire [ID_WIDTH-1:0]        s_cpl_id,
    input  wire                       s_cpl_valid
);

parameter CL_S_COUNT = $clog2(S_COUNT);
parameter CL_M_COUNT = $clog2(M_COUNT);

parameter S_INT_THREADS = S_THREADS > S_ACCEPT ? S_ACCEPT : S_THREADS;
parameter CL_S_INT_THREADS = $clog2(S_INT_THREADS);
parameter CL_S_ACCEPT = $clog2(S_ACCEPT);

function [31:0] region_width(input integer index);
    region_width = M_ADDR_WIDTH[index*32 +: 32];
endfunction

function [ADDR_WIDTH-1:0] region_mask(input integer index);
    region_mask = {ADDR_WIDTH{1'b1}} >> (ADDR_WIDTH - region_width(index));
endfunction

// default address computation
function [M_COUNT*M_REGIONS*ADDR_WIDTH-1:0] calcBaseAddrs(input [31:0] dummy);
    integer i;
    reg [ADDR_WIDTH-1:0] base;
    reg [ADDR_WIDTH-1:0] size;
    reg [ADDR_WIDTH-1:0] mask;
    begin
        calcBaseAddrs = {M_COUNT*M_REGIONS*ADDR_WIDTH{1'b0}};
        base = 0;
        for (i = 0; i < M_COUNT*M_REGIONS; i = i + 1) begin
            mask = region_mask(i);
            size = mask + 1;
            if (region_width(i) > 0) begin
                if ((base & mask) != 0) begin
                   base = base + size - (base & mask); // align
                end
                calcBaseAddrs[i * ADDR_WIDTH +: ADDR_WIDTH] = base;
                base = base + size; // increment
            end
        end
    end
endfunction

parameter M_BASE_ADDR_INT = M_BASE_ADDR ? M_BASE_ADDR : calcBaseAddrs(0);

function [ADDR_WIDTH-1:0] region_base(input integer index);
    region_base = M_BASE_ADDR_INT[index*ADDR_WIDTH +: ADDR_WIDTH];
endfunction

task show_region(input integer index);
    $display("%2d (%2d): %x / %02d -- %x-%x",
        index/M_REGIONS, index%M_REGIONS, region_base(index), region_width(index),
        region_base(index) & ~region_mask(index), region_base(index) | region_mask(index));
endtask

integer i, j;

// check configuration
initial begin
    if (S_ACCEPT < 1) begin
        $error("Error: need at least 1 accept (instance %m)");
        $finish;
    end

    if (S_THREADS < 1) begin
        $error("Error: need at least 1 thread (instance %m)");
        $finish;
    end

    if (S_THREADS > S_ACCEPT) begin
        $warning("Warning: requested thread count larger than accept count; limiting thread count to accept count (instance %m)");
    end

    if (M_REGIONS < 1) begin
        $error("Error: need at least 1 region (instance %m)");
        $finish;
    end

    for (i = 0; i < M_COUNT*M_REGIONS; i = i + 1) begin
        if (region_width(i) != 0 && (region_width(i) < 12 || region_width(i) > ADDR_WIDTH)) begin
            $error("Error: address width out of range (instance %m)");
            $finish;
        end
    end

    $display("Addressing configuration for axi_crossbar_addr instance %m");
    for (i = 0; i < M_COUNT*M_REGIONS; i = i + 1) begin
        if (region_width(i) != 0)
            show_region(i);
    end

    for (i = 0; i < M_COUNT*M_REGIONS; i = i + 1) begin
        if ((region_base(i) & region_mask(i)) != 0) begin
            $display("Region not aligned:");
            show_region(i);
            $error("Error: address range not aligned (instance %m)");
            $finish;
        end
    end

    for (i = 0; i < M_COUNT*M_REGIONS; i = i + 1) begin
        for (j = i+1; j < M_COUNT*M_REGIONS; j = j + 1) begin
            if (region_width(i) != 0 && region_width(j) != 0
                    && region_base(i) <= (region_base(j) | region_mask(j))
                    && region_base(j) <= (region_base(i) | region_mask(i))) begin
                $display("Overlapping regions:");
                show_region(i);
                show_region(j);
                $error("Error: address ranges overlap (instance %m)");
                $finish;
            end
        end
    end
end

// Count through the limit. The extra bit holds 2^32 at maximum capacity.
localparam CountWidth = S_ACCEPT > 1 ? $clog2({1'b0, S_ACCEPT} + 1'b1) : 1;

function [CountWidth-1:0] outstanding(
    input [CountWidth-1:0] count, input start, input complete
);
    begin
        outstanding = count;
        // An unmatched start adds one, an unmatched completion adds all ones.
        if (start != complete)
            outstanding = count + {{(CountWidth-1){complete}}, 1'b1};
    end
endfunction

// Decode a new address only after all commands for the previous one
// have been accepted and the input has seen its ready pulse.
wire busy = m_axi_avalid || m_wc_valid || m_rc_valid;
wire request = !busy && !s_axi_aready && s_axi_avalid;
reg [CL_M_COUNT-1:0] select_reg = 0, target;
reg [3:0] region;
// Decode errors complete through the same response path as memory
// transactions. Reserve one destination for them to keep each ID ordered.
localparam [31:0] NumRegions = M_COUNT*M_REGIONS;
localparam DestWidth = $clog2(NumRegions+1);
localparam [DestWidth-1:0] DecodeError = NumRegions[DestWidth-1:0];
reg [DestWidth-1:0] destination;
wire match = destination != DecodeError;
reg decerr = 0;

assign m_select = select_reg;
assign m_wc_select = select_reg;
assign m_wc_decerr = decerr;
assign m_rc_decerr = decerr;

// Keep even a one-bit override indexable. The leading X preserves
// out-of-range reads when a caller supplies a short mask.
localparam Secure = {1'bx, $unsigned(M_SECURE)};
localparam Connect = {1'bx, $unsigned(M_CONNECT)};

// A zero CL_M_COUNT still gives the public [-1:0] port two bits.
localparam PortWidth = CL_M_COUNT > 0 ? CL_M_COUNT : 2;
integer port, bank, slot;
always @* begin
    target = 0;
    region = 0;
    destination = DecodeError;
    for (port = 0; port < M_COUNT; port = port+1) begin
        for (bank = 0; bank < M_REGIONS; bank = bank+1) begin
            slot = port*M_REGIONS+bank;
            if (request && region_width(slot) != 0
                    && (!Secure[port] || !s_axi_aprot[1])
                    && Connect[S+port*S_COUNT]
                    && (s_axi_aaddr & ~region_mask(slot)) == region_base(slot)) begin
                target = port[PortWidth-1:0];
                region = bank[3:0];
                destination = slot[DestWidth-1:0];
            end
        end
    end
end

// Keep each active ID on one destination. A new ID takes the first
// free thread, the low set bit in the complement of active.
wire [S_INT_THREADS-1:0] active, same_id, same_dest;
wire [S_INT_THREADS-1:0] first_free = ~active & (active + 1'b1);
wire [S_INT_THREADS-1:0] selected = |same_id ? same_id : first_free;
reg [CountWidth-1:0] trans_count_reg = 0;
wire trans_limit = trans_count_reg >= S_ACCEPT[CountWidth-1:0] && !s_cpl_valid;
wire available = |same_dest || (!(|same_id) && !(&active));
reg issue;
always @* begin
    issue = 1'b0;
    if (request && !trans_limit && available)
        issue = 1'b1;
end

genvar n;
generate
    for (n = 0; n < S_INT_THREADS; n = n+1) begin : threads
        reg [ID_WIDTH-1:0] id;
        reg [DestWidth-1:0] dest;
        reg [CountWidth-1:0] count = 0;

        assign active[n] = count != 0;
        assign same_id[n] = active[n] && id == s_axi_aid;
        assign same_dest[n] = same_id[n] && dest == destination;
        wire allocate = selected[n] && issue;
        wire complete = active[n] && id == s_cpl_id && s_cpl_valid;

        always @(posedge clk) begin
            if (rst)
                count <= 0;
            else
                count <= outstanding(count, allocate, complete);

            if (allocate) begin
                id <= s_axi_aid;
                dest <= destination;
            end
        end
    end
endgenerate

wire hold_addr = m_axi_avalid && !m_axi_aready;
wire hold_wc = m_wc_valid && !m_wc_ready;
wire hold_rc = m_rc_valid && !m_rc_ready;

always @(posedge clk) begin
    if (match) begin
        select_reg <= target;
        m_axi_aregion <= region;
    end
    if (issue)
        decerr <= !match;

    s_axi_aready <= 1'b0;
    if (rst) begin
        m_axi_avalid <= 1'b0;
        m_wc_valid <= 1'b0;
        m_rc_valid <= 1'b0;
        trans_count_reg <= 0;
    end else begin
        trans_count_reg <= outstanding(trans_count_reg, issue, s_cpl_valid);
        if (!busy) begin
            m_axi_avalid <= issue && match;
            m_wc_valid <= issue && (WC_OUTPUT & 1) != 0;
            m_rc_valid <= issue && !match;
        end else begin
            m_axi_avalid <= hold_addr;
            m_wc_valid <= hold_wc;
            m_rc_valid <= hold_rc;
            if (!hold_addr && !hold_wc && !hold_rc)
                s_axi_aready <= 1'b1;
        end
    end
end

endmodule

`resetall
