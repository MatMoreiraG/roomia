//! Canonical ABI bindings for the wasm32 Roomia world.

use std::{mem::MaybeUninit, ptr};

#[cfg(target_arch = "wasm32")]
pub const COMPONENT_TYPE: &[u8; include_bytes!(concat!(env!("OUT_DIR"), "/component-type.bin"))
     .len()] = include_bytes!(concat!(env!("OUT_DIR"), "/component-type.bin"));

macro_rules! host_imports {
    ($module:literal; $(
        #[link_name = $link:literal]
        fn $name:ident($($arg:ident: $ty:ty),*) $(-> $ret:ty)?;
    )+) => {
        #[cfg(target_arch = "wasm32")]
        #[link(wasm_import_module = $module)]
        unsafe extern "C" {
            $(
                #[link_name = $link]
                fn $name($($arg: $ty),*) $(-> $ret)?;
            )+
        }

        $(
            #[cfg(not(target_arch = "wasm32"))]
            unsafe fn $name($(_: $ty),*) $(-> $ret)? {
                panic!("{}#{} requires a Roomia Wasm host", $module, $link);
            }
        )+
    };
}

#[derive(Clone, Copy)]
#[repr(C)]
struct RawList<T> {
    data: *mut T,
    len: usize,
}

impl<T> RawList<T> {
    unsafe fn into_vec(self) -> Vec<T> {
        if self.len == 0 {
            Vec::new()
        } else {
            // Canonical ABI list storage comes from the guest's cabi_realloc.
            unsafe { Vec::from_raw_parts(self.data, self.len, self.len) }
        }
    }
}

impl RawList<u8> {
    unsafe fn into_string(self) -> String {
        String::from_utf8(unsafe { self.into_vec() }).expect("canonical ABI string is UTF-8")
    }
}

/// `types.error`: a one-byte case tag, then the message at offset 4.
#[derive(Clone, Copy)]
#[repr(C)]
struct RawError {
    tag: u8,
    message: RawList<u8>,
}

impl RawError {
    unsafe fn lift(self) -> crate::types::Error {
        use crate::types::Error;

        let message = unsafe { self.message.into_string() };
        match self.tag {
            0 => Error::Denied(message),
            1 => Error::Limit(message),
            2 => Error::Invalid(message),
            3 => Error::Unavailable(message),
            4 => Error::Failed(message),
            _ => unreachable!("canonical ABI error tag"),
        }
    }
}

/// `result<_, error>`: the error sits at offset 4, after the tag.
#[repr(C)]
struct RawUnitResult {
    tag: u8,
    error: RawError,
}

impl RawUnitResult {
    /// # Safety
    /// `out` must hold a result the host wrote.
    unsafe fn lift(out: *const Self) -> Result<(), crate::types::Error> {
        unsafe {
            if ptr::addr_of!((*out).tag).read() == 0 {
                return Ok(());
            }
            Err(ptr::addr_of!((*out).error).read().lift())
        }
    }
}

pub mod host {
    use super::{MaybeUninit, RawList};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Level {
        Debug,
        Info,
        Warn,
        Error,
    }

    host_imports! { "roomia:plugin/host@0.1.0";
        #[link_name = "api-version"]
        fn raw_api_version(out: *mut RawList<u8>);
        #[link_name = "plugin-id"]
        fn raw_plugin_id(out: *mut RawList<u8>);
        #[link_name = "log"]
        fn raw_log(level: u32, data: *const u8, len: usize);
        #[link_name = "now-ms"]
        fn raw_now_ms() -> u64;
        #[link_name = "random"]
        fn raw_random(len: u32, out: *mut RawList<u8>);
    }

    pub fn api_version() -> String {
        let mut out = MaybeUninit::uninit();
        unsafe {
            raw_api_version(out.as_mut_ptr());
            out.assume_init().into_string()
        }
    }

    pub fn plugin_id() -> String {
        let mut out = MaybeUninit::uninit();
        unsafe {
            raw_plugin_id(out.as_mut_ptr());
            out.assume_init().into_string()
        }
    }

    pub fn log(level: Level, message: &str) {
        unsafe { raw_log(level as u32, message.as_ptr(), message.len()) }
    }

    pub fn now_ms() -> u64 {
        unsafe { raw_now_ms() }
    }

    pub fn random(len: u32) -> Vec<u8> {
        let mut out = MaybeUninit::uninit();
        unsafe {
            raw_random(len, out.as_mut_ptr());
            out.assume_init().into_vec()
        }
    }
}

pub mod settings {
    use super::{MaybeUninit, RawError, RawList, ptr};
    pub use crate::types::{Error, Value};

    #[derive(Clone, Copy)]
    #[repr(C)]
    union RawValuePayload {
        string: RawList<u8>,
        int: i64,
        float: f64,
        boolean: u8,
        list: RawList<RawList<u8>>,
    }

    #[derive(Clone, Copy)]
    #[repr(C)]
    struct RawValue {
        tag: u8,
        payload: RawValuePayload,
    }

    #[derive(Clone, Copy)]
    #[repr(C)]
    struct RawOptionValue {
        tag: u8,
        value: RawValue,
    }

    /// `result<option<value>, error>`: tag, then the payload at offset 8.
    #[repr(C)]
    union RawGetPayload {
        value: RawOptionValue,
        error: RawError,
    }

    #[repr(C)]
    struct RawGet {
        tag: u8,
        payload: RawGetPayload,
    }

    /// `result<list<string>, error>`: tag, then the payload at offset 4.
    #[repr(C)]
    union RawKeysPayload {
        keys: RawList<RawList<u8>>,
        error: RawError,
    }

    #[repr(C)]
    struct RawKeys {
        tag: u8,
        payload: RawKeysPayload,
    }

    host_imports! { "roomia:plugin/settings@0.1.0";
        #[link_name = "get"]
        fn raw_get(key: *const u8, len: usize, out: *mut RawGet);
        #[link_name = "keys"]
        fn raw_keys(out: *mut RawKeys);
    }

    pub fn get(key: &str) -> Result<Option<Value>, Error> {
        let mut out = MaybeUninit::uninit();
        let out = out.as_mut_ptr();
        unsafe {
            raw_get(key.as_ptr(), key.len(), out);
            let payload = ptr::addr_of!((*out).payload);
            if ptr::addr_of!((*out).tag).read() != 0 {
                return Err(ptr::addr_of!((*payload).error).read().lift());
            }

            let option = ptr::addr_of!((*payload).value);
            if ptr::addr_of!((*option).tag).read() == 0 {
                return Ok(None);
            }
            let value = ptr::addr_of!((*option).value);
            let payload = ptr::addr_of!((*value).payload);
            Ok(Some(match ptr::addr_of!((*value).tag).read() {
                0 => Value::Str(ptr::addr_of!((*payload).string).read().into_string()),
                1 => Value::Int(ptr::addr_of!((*payload).int).read()),
                2 => Value::Float(ptr::addr_of!((*payload).float).read()),
                3 => Value::Boolean(ptr::addr_of!((*payload).boolean).read() != 0),
                4 => Value::List(lift_strings(ptr::addr_of!((*payload).list).read())),
                _ => unreachable!("canonical ABI value tag"),
            }))
        }
    }

    pub fn keys() -> Result<Vec<String>, Error> {
        let mut out = MaybeUninit::uninit();
        let out = out.as_mut_ptr();
        unsafe {
            raw_keys(out);
            let payload = ptr::addr_of!((*out).payload);
            if ptr::addr_of!((*out).tag).read() != 0 {
                return Err(ptr::addr_of!((*payload).error).read().lift());
            }
            Ok(lift_strings(ptr::addr_of!((*payload).keys).read()))
        }
    }

    unsafe fn lift_strings(raw: RawList<RawList<u8>>) -> Vec<String> {
        unsafe { raw.into_vec() }
            .into_iter()
            .map(|item| unsafe { item.into_string() })
            .collect()
    }
}

pub mod timer {
    use super::{MaybeUninit, RawError, RawUnitResult, ptr};
    pub use crate::types::Error;

    #[repr(C)]
    union RawIntervalPayload {
        id: u32,
        error: RawError,
    }

    #[repr(C)]
    struct RawInterval {
        tag: u8,
        payload: RawIntervalPayload,
    }

    host_imports! { "roomia:plugin/timer@0.1.0";
        #[link_name = "set-interval"]
        fn raw_set_interval(ms: u32, out: *mut RawInterval);
        #[link_name = "clear"]
        fn raw_clear(id: u32, out: *mut RawUnitResult);
    }

    pub fn set_interval(ms: u32) -> Result<u32, Error> {
        let mut out = MaybeUninit::uninit();
        let out = out.as_mut_ptr();
        unsafe {
            raw_set_interval(ms, out);
            let payload = ptr::addr_of!((*out).payload);
            if ptr::addr_of!((*out).tag).read() == 0 {
                return Ok(ptr::addr_of!((*payload).id).read());
            }
            Err(ptr::addr_of!((*payload).error).read().lift())
        }
    }

    pub fn clear(id: u32) -> Result<(), Error> {
        let mut out = MaybeUninit::uninit();
        let out = out.as_mut_ptr();
        unsafe {
            raw_clear(id, out);
            RawUnitResult::lift(out)
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub use guest::{init, on_event, post_result, shutdown};

#[cfg(target_arch = "wasm32")]
mod guest {
    use super::{MaybeUninit, RawList, ptr};
    use crate::{Event, Guest};

    #[repr(C)]
    struct RawGuestResult {
        tag: u8,
        message: RawList<u8>,
    }

    // The component host completes each call and post-return before calling again.
    static mut RESULT: MaybeUninit<RawGuestResult> = MaybeUninit::uninit();

    fn lower_result(result: Result<(), String>) -> *mut u8 {
        let (tag, message) = match result {
            Ok(()) => (
                0,
                RawList {
                    data: ptr::null_mut(),
                    len: 0,
                },
            ),
            Err(message) => {
                let bytes = message.into_bytes().into_boxed_slice();
                let len = bytes.len();
                let data = Box::into_raw(bytes).cast::<u8>();
                (1, RawList { data, len })
            }
        };
        let out = (&raw mut RESULT).cast::<RawGuestResult>();
        unsafe { out.write(RawGuestResult { tag, message }) };
        out.cast()
    }

    /// # Safety
    /// Call through the component ABI, with any previous result already released.
    pub unsafe fn init<G: Guest>() -> *mut u8 {
        wit_bindgen::rt::maybe_link_cabi_realloc();
        wit_bindgen::rt::run_ctors_once();
        lower_result(G::init())
    }

    /// # Safety
    /// Call through the component ABI, which supplies the tag and owned event data.
    pub unsafe fn on_event<G: Guest>(tag: u32, data: u32, len: usize) -> *mut u8 {
        wit_bindgen::rt::run_ctors_once();
        let event = match tag {
            0 => Event::Timer(data),
            1 => Event::RoomChanged,
            2 => Event::SettingsChanged,
            3 | 4 => {
                let raw = RawList {
                    data: data as *mut u8,
                    len,
                };
                let message = unsafe { raw.into_string() };
                if tag == 3 {
                    Event::Granted(message)
                } else {
                    Event::Revoked(message)
                }
            }
            _ => unreachable!("canonical ABI event tag"),
        };
        lower_result(G::on_event(event))
    }

    pub fn shutdown<G: Guest>() {
        wit_bindgen::rt::run_ctors_once();
        G::shutdown();
    }

    /// # Safety
    /// `result` must point to the outstanding return value from `init` or `on_event`.
    pub unsafe fn post_result(result: *mut u8) {
        let result = unsafe { result.cast::<RawGuestResult>().read() };
        if result.tag == 1 {
            drop(unsafe { result.message.into_vec() });
        }
    }
}
