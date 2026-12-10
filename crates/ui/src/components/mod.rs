//! The components every application needs.

pub mod alert;
pub mod avatar;
pub mod badge;
pub mod button;
pub mod card;
pub mod checkbox;
pub mod clipboard;
pub mod code;
pub mod combobox;
pub mod command_palette;
pub mod common;
pub mod dialog;
pub mod dropdown_menu;
pub mod empty_state;
pub mod field;
pub mod grain;
pub mod highlight;
pub mod input;
pub mod kbd;
pub mod markdown;
pub mod menu;
pub mod popover;
pub mod scroll_area;
pub mod scrollbar;
pub mod segmented;
pub mod select;
pub mod separator;
pub mod sidebar;
pub mod spinner;
pub mod status_dot;
pub mod switch;
pub mod tabs;
#[cfg(not(target_arch = "wasm32"))]
pub mod terminal;
pub mod toast;
pub mod toggle;
pub mod tooltip;
pub mod tree;

mod utils;
