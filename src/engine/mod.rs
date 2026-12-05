//! The expression engine: front ends lower source code to a shared IR that an
//! interpreter evaluates against host objects (variant, INFO, samples).

pub mod interp;
pub mod ir;
pub mod js;
pub mod py;
pub mod pyrt;
pub mod value;

/// The language of an expression or functions file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Lang {
    Js,
    Py,
}
