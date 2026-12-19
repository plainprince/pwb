//! Parser for PlainWeb site directories and `.pml`, `.pss`, `.js` files (`pwb-web::parse`).

mod components;
mod confine;
mod error;
mod pml;
mod site;
mod style;

#[cfg(test)]
mod tests;

pub(crate) use confine::{is_relative_inside, within};
pub use error::ParseError;
pub use pml::parse_pml_markup;
pub use site::{parse_site_directory, ParsedSite};
pub use style::{apply_stylesheet, parse_pss_stylesheet, style_property_to_attr};
