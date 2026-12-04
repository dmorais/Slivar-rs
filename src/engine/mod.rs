//! The expression engine: front ends lower source code to a shared IR that an
//! interpreter evaluates against host objects (variant, INFO, samples).

pub mod interp;
pub mod ir;
pub mod js;
pub mod value;
