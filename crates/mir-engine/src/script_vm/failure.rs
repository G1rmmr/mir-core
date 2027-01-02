//! Carry a host rejection through the VM's normal unwind path. Synchronous
//! callbacks never share a VM across threads. Keep the error and its text
//! together until the diagnostic has consumed it, then reuse both.
use super::Error;
use std::{fmt, ops::Deref};

#[derive(Debug)]
pub(crate) enum CallError {
    Borrowed(&'static str),
    Owned(String),
    #[cfg(feature = "zero-alloc")]
    Host(Prepared),
}

impl From<&'static str> for CallError {
    fn from(value: &'static str) -> Self {
        Self::Borrowed(value)
    }
}

impl From<String> for CallError {
    fn from(value: String) -> Self {
        Self::Owned(value)
    }
}

impl Deref for CallError {
    type Target = str;
    fn deref(&self) -> &str {
        match self {
            Self::Borrowed(s) => s,
            Self::Owned(s) => s,
            #[cfg(feature = "zero-alloc")]
            Self::Host(error) => {
                &error
                    .0
                    .as_ref()
                    .unwrap()
                    .downcast_ref::<Message>()
                    .unwrap()
                    .0
            }
        }
    }
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self)
    }
}

#[cfg(feature = "zero-alloc")]
#[derive(Debug)]
struct Message(String);

#[cfg(feature = "zero-alloc")]
impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(all(feature = "zero-alloc", target_arch = "wasm32"))]
impl wasmi::core::HostError for Message {}

#[cfg(feature = "zero-alloc")]
#[derive(Debug)]
pub(crate) struct Prepared(Option<Error>);

#[cfg(feature = "zero-alloc")]
impl Drop for Prepared {
    fn drop(&mut self) {
        let _ = SPARE.try_with(|slot| slot.set(self.0.take()));
    }
}

#[cfg(feature = "zero-alloc")]
thread_local! {
    static SPARE: std::cell::Cell<Option<Error>> = std::cell::Cell::new(Some(spare()));
}

#[cfg(feature = "zero-alloc")]
fn spare() -> Error {
    // Includes the longest interpolated event text plus its diagnostic.
    let message = Message(String::with_capacity(crate::MAX_EVENT_TEXT_BYTES + 128));
    #[cfg(target_arch = "wasm32")]
    {
        Error::abort(message)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        Error::msg(message)
    }
}

#[cfg(feature = "zero-alloc")]
pub(super) fn prepare() {
    SPARE.with(|slot| {
        slot.set(Some(slot.take().unwrap_or_else(spare)));
    });
}

pub(super) fn host_error(message: impl fmt::Display) -> Error {
    #[cfg(feature = "zero-alloc")]
    {
        use fmt::Write;
        // A direct API caller may still own an earlier failure. Never overwrite it.
        let mut error = SPARE.take().unwrap_or_else(spare);
        let text = &mut error
            .downcast_mut::<Message>()
            .expect("prepared host message")
            .0;
        text.clear();
        write!(text, "{message}").expect("writing to String");
        error
    }
    #[cfg(all(not(feature = "zero-alloc"), target_arch = "wasm32"))]
    {
        Error::new(message.to_string())
    }
    #[cfg(all(not(feature = "zero-alloc"), not(target_arch = "wasm32")))]
    {
        Error::msg(message.to_string())
    }
}

pub(super) fn callback_error(error: Error) -> CallError {
    #[cfg(feature = "zero-alloc")]
    if error.downcast_ref::<Message>().is_some() {
        return CallError::Host(Prepared(Some(error)));
    }
    #[cfg(all(feature = "zero-alloc", target_arch = "wasm32"))]
    if let Some(code) = error.as_trap_code() {
        return CallError::Borrowed(code.trap_message());
    }
    CallError::Owned(format!("{error:#}"))
}

#[cfg(all(test, feature = "zero-alloc"))]
#[test]
fn validation_failures_reuse_the_host_message() {
    prepare();
    let sample = allocation_counter::measure(|| {
        for _ in 0..3 {
            let bad_path = crate::scene::validate_sound_path_ref("../sound.wav").unwrap_err();
            assert_eq!(
                &*callback_error(host_error(bad_path)),
                "Invalid sound asset path"
            );
            let bad_name = crate::time::Ident::try_name("0invalid").unwrap_err();
            assert!(callback_error(host_error(bad_name)).starts_with("Names must start"));
            let range = crate::time::TweenValueError::Range(-1., 1.);
            assert_eq!(
                &*callback_error(host_error(range)),
                "tween values must be finite and within -1 to 1"
            );
            let limit = crate::runtime::events::EmitError::Limit;
            assert!(callback_error(host_error(limit)).contains("user events"));
        }
    });
    assert_eq!(sample.count_total, 0, "{sample:?}");
}
