//! Rust guest bindings for the Roomia plugin API.
//!
//! Implement [`Guest`] and call [`export!`] with the implementing type to
//! expose the plugin's entry points. The host API can be compiled on native
//! targets, where calling a host function panics.

#[doc(hidden)]
pub mod abi;

pub use abi::{host, settings, timer};

pub mod types {
    #[derive(Debug, Clone, PartialEq)]
    pub enum Value {
        Str(String),
        Int(i64),
        Float(f64),
        Boolean(bool),
        List(Vec<String>),
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Error {
        Denied(String),
        Limit(String),
        Invalid(String),
        Unavailable(String),
        Failed(String),
    }

    impl std::fmt::Display for Error {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let (kind, message) = match self {
                Self::Denied(message) => ("denied", message),
                Self::Limit(message) => ("limit", message),
                Self::Invalid(message) => ("invalid", message),
                Self::Unavailable(message) => ("unavailable", message),
                Self::Failed(message) => ("failed", message),
            };
            write!(f, "{kind}: {message}")
        }
    }

    impl std::error::Error for Error {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Timer(u32),
    RoomChanged,
    SettingsChanged,
    Granted(String),
    Revoked(String),
}

pub trait Guest {
    fn init() -> Result<(), String>;
    fn on_event(event: Event) -> Result<(), String>;
    fn shutdown();
}

/// Export the Roomia component entry points for a type implementing [`Guest`].
#[macro_export]
macro_rules! export {
    ($guest:ty) => {
        #[cfg(not(target_arch = "wasm32"))]
        const _: fn() -> Result<(), String> = <$guest as $crate::Guest>::init;

        #[cfg(target_arch = "wasm32")]
        const _: () = {
            #[used]
            #[unsafe(link_section = "component-type:roomia:plugin@0.1.0")]
            static COMPONENT_TYPE: [u8; $crate::abi::COMPONENT_TYPE.len()] =
                *$crate::abi::COMPONENT_TYPE;

            #[unsafe(export_name = "roomia:plugin/guest@0.1.0#init")]
            unsafe extern "C" fn init() -> *mut u8 {
                unsafe { $crate::abi::init::<$guest>() }
            }

            #[unsafe(export_name = "roomia:plugin/guest@0.1.0#on-event")]
            unsafe extern "C" fn on_event(tag: u32, data: u32, len: usize) -> *mut u8 {
                unsafe { $crate::abi::on_event::<$guest>(tag, data, len) }
            }

            #[unsafe(export_name = "roomia:plugin/guest@0.1.0#shutdown")]
            extern "C" fn shutdown() {
                $crate::abi::shutdown::<$guest>();
            }

            #[unsafe(export_name = "cabi_post_roomia:plugin/guest@0.1.0#init")]
            unsafe extern "C" fn post_init(result: *mut u8) {
                unsafe { $crate::abi::post_result(result) }
            }

            #[unsafe(export_name = "cabi_post_roomia:plugin/guest@0.1.0#on-event")]
            unsafe extern "C" fn post_on_event(result: *mut u8) {
                unsafe { $crate::abi::post_result(result) }
            }
        };
    };
}
