//! The GroveShell UI kit: the design tokens, icon set, Direct2D device
//! layer and painter shared by `apps/ui` and `apps/settings`.
//!
//! This exists because both binaries draw the same shell: the settings
//! window is not a different product with a different look, and the one
//! time it had its own palette it drifted into something that matched
//! neither Windows nor the shell.

pub mod canvas;
pub mod design;
pub mod glyph;
pub mod gpu;
pub mod hover;
pub mod icons;
pub mod rows;
pub mod runtime;
pub mod text;
pub mod theme;
