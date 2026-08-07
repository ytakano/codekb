//! Fixture: a blanket impl (`impl<T: Marker> Blanket for T`).
//!
//! The impl block's own `implements` edge is a base fact stored once, at the
//! impl symbol itself; the per-concrete-type instantiation (e.g. for
//! `Widget`) is derived, not a base fact.

pub trait Marker {}

pub trait Blanket {
    fn describe(&self) -> &'static str;
}

impl<T: Marker> Blanket for T {
    fn describe(&self) -> &'static str {
        "blanket"
    }
}

pub struct Widget;

impl Marker for Widget {}

pub fn describe_widget(w: &Widget) -> &'static str {
    w.describe()
}
