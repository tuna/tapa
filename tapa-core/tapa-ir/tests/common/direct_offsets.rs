//! Feed the same RTL declarations to child wiring and packaged RTL lookup.

pub fn check(resolve: impl Fn(&str, Option<&str>) -> String) {
    let mut cases = include_str!("../../testdata/naming_conventions.tsv")
        .lines()
        .filter_map(|line| line.strip_prefix("direct_offset_port\t"))
        .peekable();
    assert!(cases.peek().is_some(), "missing direct_offset_port cases");
    for line in cases {
        let (base, names) = line.split_once('\t').unwrap();
        let mut pins: Vec<_> = names.split('\t').collect();
        assert!(pins.len() >= 2, "probe list needs candidates: {line}");
        let preferred = pins[0];
        let check = |rtl: &str, expected: &str| {
            assert_eq!(resolve(base, Some(rtl)), expected, "{line}: {rtl}");
        };
        for pin in &pins {
            check(
                &format!("module m(input wire [63:0] {pin}); endmodule"),
                pin,
            );
            // A comment must never mask the only declared candidate.
            check(
                &format!("// {preferred}\nmodule m({pin});\ninput [63:0] {pin};\nendmodule"),
                pin,
            );
        }
        // Declaration order must not select the address.
        let all = pins.join(", ");
        check(
            &format!("module m({all});\ninput [63:0] {all};\nendmodule"),
            preferred,
        );
        pins.reverse();
        let all = pins.join(", ");
        check(
            &format!("module m(input wire [63:0] {all}); endmodule"),
            preferred,
        );
        check("module m(ap_clk); input ap_clk; endmodule", preferred);
        assert_eq!(resolve(base, None), preferred, "{line}");
    }
}
