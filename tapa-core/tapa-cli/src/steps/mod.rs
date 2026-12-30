//! Subcommand handlers — one module per CLI command.
//!
//! Each module exposes a clap `Args` struct (named `<Step>Args` to keep
//! clap's argument-group names unique under flatten) and a
//! `run(&args, ctx)` entry point. The dispatcher in `chain.rs` wires
//! each module up through clap's `Subcommand` derive.
//!
//! Flow selection stays typed as `tapa_ir::Target`; dispatch is exhaustive so
//! adding a target flags every step that must handle it.

/// Give each model variant a CLI spelling and optional help text.
/// An exhaustive match requires a spelling for every variant.
macro_rules! choices {
    ($ty:ident { $($variant:ident: $name:literal $(=> $help:literal)?),+ $(,)? }) => {{
        use clap::builder::{EnumValueParser, PossibleValue, TypedValueParser};

        #[derive(Clone)]
        struct Label($ty);

        impl clap::ValueEnum for Label {
            fn value_variants<'a>() -> &'a [Self] {
                &[$(Self($ty::$variant),)+]
            }

            fn to_possible_value(&self) -> Option<PossibleValue> {
                Some(match self.0 {
                    $($ty::$variant => PossibleValue::new($name)$(.help($help))?,)+
                })
            }
        }

        EnumValueParser::<Label>::new().map(|value| value.0)
    }};
}

pub mod analyze;
pub mod floorplan;
pub mod gcc;
pub mod link;
pub mod meta;
pub mod pack;
pub mod synth;
pub mod version;
