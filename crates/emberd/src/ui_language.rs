//! Diagnostics from the bundled CLI inherit the language selected for Ember.app.
pub fn text<'a>(english: &'a str, chinese: &'a str) -> &'a str {
    if english_ui() { english } else { chinese }
}

pub fn english_ui() -> bool {
    std::env::var_os("EMBER_UI_LANGUAGE").as_deref() == Some(std::ffi::OsStr::new("en"))
}

macro_rules! message {
    ($english:literal, $chinese:literal $(, $arg:expr)* $(,)?) => {
        if $crate::ui_language::english_ui() {
            format!($english $(, $arg)*)
        } else {
            format!($chinese $(, $arg)*)
        }
    };
}
pub(crate) use message;
