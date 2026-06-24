#![feature(generic_const_exprs)]
#![allow(incomplete_features, reason = "generic_const_exprs is experimental")]

//! Core infrastructure for formula-based layout computation.

pub mod css;
pub mod db;
pub mod formula;
pub mod rayon_dispatch;
pub mod types;

// Re-export at crate root
pub use css::*;
pub use db::*;
pub use formula::{
    Aggregation, DependencyFlags, FloatSide, Formula, FormulaDependency, FormulaList, ImperativeFn,
    LineAggregateParams, LineItemAggregateParams, MeasureAxis, MeasureMode, Operation,
    PrevLinesAggregateParams, QueryFn, ResolveContext, StylerAccess, StylerFactory,
    TextMeasurement, apply_operation, css_sentinel, record_children_read, record_css_read,
    record_scroll_read, record_viewport_height_read, record_viewport_width_read,
};
pub use rayon_dispatch::rayon_dispatch;
pub use types::*;
