//! macOS-only glue: an AppKit crash guard and Dock-icon visibility.

use std::panic::AssertUnwindSafe;
use std::sync::OnceLock;

use objc2::MainThreadMarker;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::sel;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSRunningApplication};

// ------------------------------------------------------------ crash guard --
//
// On macOS 27, AppKit's Touch Bar responder tracking can call
// -[_NSTouchBarFinderObservation invalidate] for an observation whose KVO
// registration never happened. -removeObserver:forKeyPath: then throws, the
// exception reaches the display cycle uncaught, and the app aborts (seen a few
// seconds after launch, around menu/focus changes). invalidate only tears the
// observation down, so when it throws there is nothing left to remove: we run
// the original inside an Objective-C @try and drop that exception. Anything
// other than the expected NSRangeException is re-thrown unchanged.

type InvalidateFn = unsafe extern "C-unwind" fn(*mut AnyObject, Sel);

static ORIGINAL_INVALIDATE: OnceLock<InvalidateFn> = OnceLock::new();
static CAUGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

unsafe extern "C-unwind" fn guarded_invalidate(this: *mut AnyObject, cmd: Sel) {
    let Some(original) = ORIGINAL_INVALIDATE.get().copied() else {
        return;
    };
    // SAFETY: calling the original implementation with its own receiver/selector.
    let result = objc2::exception::catch(AssertUnwindSafe(|| unsafe { original(this, cmd) }));
    let Err(Some(e)) = result else { return };
    if exception_name(&e).as_deref() != Some("NSRangeException") {
        objc2::exception::throw(e);
    }
    CAUGHT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    eprintln!("note: ignored AppKit Touch Bar exception in -[_NSTouchBarFinderObservation invalidate]: {e:?}");
}

fn exception_name(e: &objc2::exception::Exception) -> Option<String> {
    // SAFETY: -[NSException name] returns an NSString (or nil).
    let name: Option<objc2::rc::Retained<objc2_foundation::NSString>> = unsafe { objc2::msg_send![e, name] };
    name.map(|n| n.to_string())
}

/// Install the guard (once). A no-op if AppKit ever drops the private class
/// or stops declaring the method itself.
pub fn install_touchbar_guard() -> bool {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some(cls) = AnyClass::get(c"_NSTouchBarFinderObservation") else {
            return;
        };
        // Only patch a method the class declares itself; patching an
        // inherited one would change every other subclass of its parent.
        let methods = cls.instance_methods();
        let Some(method) = methods.iter().find(|m| m.name() == sel!(invalidate)) else {
            return;
        };
        // SAFETY: `invalidate` takes no arguments and returns void, matching
        // `guarded_invalidate`'s signature; the previous IMP is stored first.
        unsafe {
            let ours: Imp = std::mem::transmute::<InvalidateFn, Imp>(guarded_invalidate);
            let previous = method.set_implementation(ours);
            let _ = ORIGINAL_INVALIDATE.set(std::mem::transmute::<Imp, InvalidateFn>(previous));
        }
    });
    ORIGINAL_INVALIDATE.get().is_some()
}

/// Developer self-test (`IOS_REFRESHER_SELFTEST_TOUCHBAR=1`): invalidate a
/// fresh, never-registered observation — exactly the crashing case — and
/// report whether the guard absorbed the exception.
pub fn touchbar_selftest() -> String {
    let installed = std::env::var_os("IOS_REFRESHER_SELFTEST_NOGUARD").is_none() && install_touchbar_guard();
    let Some(cls) = AnyClass::get(c"_NSTouchBarFinderObservation") else {
        return "class not present on this macOS".into();
    };
    // Rebuild the crash's state: an observation whose object/key path were
    // never registered with KVO, so -removeObserver:forKeyPath: throws.
    // SAFETY: KVC on the class's own ivars (_object, _keyPaths); NSObject and
    // NSSet<NSString> match their declared types.
    unsafe {
        use objc2_foundation::{NSObject, NSSet, NSString};
        let obs: *mut AnyObject = objc2::msg_send![cls, new];
        let target = NSObject::new();
        let key = NSString::from_str("touchBar");
        let paths = NSSet::from_slice(&[&*key]);
        let _: () = objc2::msg_send![obs, setValue: &*target, forKey: &*NSString::from_str("object")];
        let _: () = objc2::msg_send![obs, setValue: &*paths, forKey: &*NSString::from_str("keyPaths")];
        // invalidate only tears down when _observer is set (it is just released).
        let marker = NSObject::new();
        let _: () = objc2::msg_send![obs, setValue: &*marker, forKey: &*NSString::from_str("observer")];
        let _: () = objc2::msg_send![obs, invalidate];
    }
    format!(
        "guard installed: {installed}; invalidate on an unregistered observation returned normally (no abort); exceptions caught: {}",
        CAUGHT.load(std::sync::atomic::Ordering::Relaxed)
    )
}

// ------------------------------------------------------------------- dock --

/// Show (`true`) or hide the Dock icon. Hidden = menu-bar-only app.
pub fn set_dock_visible(visible: bool) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    let policy = if visible {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    };
    app.setActivationPolicy(policy);
    if visible {
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
    }
}

/// The app is frontmost (e.g. the user just launched it again from Finder,
/// which macOS turns into "activate the running copy").
pub fn is_active() -> bool {
    NSRunningApplication::currentApplication().isActive()
}
