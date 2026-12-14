//! Bluetooth hand-over through IOBluetooth, called with the Objective-C
//! runtime directly so the crate needs no dependencies.
//!
//! A Magic Keyboard or Magic Mouse remembers a single host. To move it, the
//! Mac that has it removes the pairing (`begin_release`), which makes the
//! device pairable again, and the other Mac pairs and connects (`take`).
//! Only dropping the connection is not enough: a device that was not told
//! over a live link that it is unpaired keeps waiting for its old host and
//! ignores the other Mac until it is switched off and on.
//! Everything here must run on the thread that turns the run loop (`spin`).

use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};
use std::time::{Duration, Instant};

type Id = *mut c_void;
type Sel = *const c_void;

#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_allocateClassPair(superclass: Id, name: *const c_char, extra_bytes: usize) -> Id;
    fn objc_registerClassPair(class: Id);
    fn class_addMethod(class: Id, sel: Sel, imp: *const c_void, types: *const c_char) -> bool;
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "Foundation", kind = "framework")]
extern "C" {}

#[link(name = "IOBluetooth", kind = "framework")]
extern "C" {}

#[link(name = "CoreBluetooth", kind = "framework")]
extern "C" {}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
    fn CFRunLoopGetCurrent() -> *const c_void;
    fn CFRunLoopStop(run_loop: *const c_void);
}

fn sel(name: &str) -> Sel {
    let c = CString::new(name).unwrap();
    unsafe { sel_registerName(c.as_ptr()) }
}

fn class(name: &str) -> Id {
    let c = CString::new(name).unwrap();
    unsafe { objc_getClass(c.as_ptr()) }
}

/// `msg!(ReturnType, receiver, "selector:", arg => ArgType, ...)`
macro_rules! msg {
    ($ret:ty, $obj:expr, $sel:expr $(, $arg:expr => $ty:ty)*) => {{
        let f: unsafe extern "C" fn(Id, Sel $(, $ty)*) -> $ret =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f($obj, sel($sel) $(, $arg)*)
    }};
}

fn nsstring(s: &str) -> Id {
    let c = CString::new(s).unwrap();
    unsafe { msg!(Id, class("NSString"), "stringWithUTF8String:", c.as_ptr() => *const c_char) }
}

fn rust_string(ns: Id) -> String {
    if ns.is_null() {
        return String::new();
    }
    unsafe {
        let p = msg!(*const c_char, ns, "UTF8String");
        if p.is_null() {
            String::new()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

/// `CFRunLoopRunInMode` result when the mode has no sources to wait on.
const RUN_LOOP_FINISHED: i32 = 1;

/// Lets IOBluetooth deliver its callbacks for `seconds`. Before IOBluetooth
/// has registered any source the run loop returns at once, so the remaining
/// time is slept instead of spun.
pub fn spin(seconds: f64) {
    let start = Instant::now();
    let result = unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, seconds, 0) };
    if result == RUN_LOOP_FINISHED {
        let left = Duration::from_secs_f64(seconds).saturating_sub(start.elapsed());
        std::thread::sleep(left);
    }
}

/// Runs `f` inside an autorelease pool, so the Objective-C objects that the
/// Bluetooth calls hand back are freed when it returns, even if it panics.
/// The agent wraps each turn of its loop in one; a single pool for the whole
/// process would only ever grow.
pub fn with_pool<T>(f: impl FnOnce() -> T) -> T {
    struct Pool(*mut c_void);
    impl Drop for Pool {
        fn drop(&mut self) {
            unsafe { objc_autoreleasePoolPop(self.0) }
        }
    }
    let _pool = Pool(unsafe { objc_autoreleasePoolPush() });
    f()
}

/// Whether macOS lets this program use Bluetooth. Without the permission
/// IOBluetooth still answers, but bluetoothd ignores the program: a pairing
/// "starts" and then nothing answers it. A new build of the program needs
/// the permission again, since macOS knows an unsigned program by its hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Allowed,
    /// Not asked yet, or the question was dismissed.
    NotAnswered,
    Denied,
}

pub fn access() -> Access {
    unsafe {
        let manager = class("CBManager");
        // Before macOS 10.15 there is no per-program permission.
        if manager.is_null() || !msg!(bool, manager, "respondsToSelector:", sel("authorization") => Sel) {
            return Access::Allowed;
        }
        // CBManagerAuthorization: not determined, restricted, denied, allowed always.
        match msg!(isize, manager, "authorization") {
            3 => Access::Allowed,
            0 => Access::NotAnswered,
            _ => Access::Denied,
        }
    }
}

/// The error of a step given up because the user cancelled the switch.
pub const CANCELLED: &str = "cancelled";

/// "AA:BB:CC:DD:EE:02", "aa-bb-cc-dd-ee-02" or "AABBCCDDEE02" -> "aa-bb-cc-dd-ee-02"
pub fn normalize(address: &str) -> Option<String> {
    let hex: String = address.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 12 {
        return None;
    }
    let pairs: Vec<String> = hex
        .to_lowercase()
        .as_bytes()
        .chunks(2)
        .map(|pair| String::from_utf8_lossy(pair).into_owned())
        .collect();
    Some(pairs.join("-"))
}

pub struct Device {
    object: Id,
    pub address: String,
}

impl Device {
    pub fn with_address(address: &str) -> Result<Device, String> {
        let address = normalize(address).ok_or(format!("bad Bluetooth address: {address}"))?;
        let object = unsafe {
            msg!(Id, class("IOBluetoothDevice"), "deviceWithAddressString:", nsstring(&address) => Id)
        };
        if object.is_null() {
            return Err(format!("IOBluetooth does not know {address}"));
        }
        Ok(Device { object, address })
    }

    pub fn name(&self) -> String {
        unsafe { rust_string(msg!(Id, self.object, "nameOrAddress")) }
    }

    pub fn is_paired(&self) -> bool {
        unsafe { msg!(bool, self.object, "isPaired") }
    }

    pub fn is_connected(&self) -> bool {
        unsafe { msg!(bool, self.object, "isConnected") }
    }

    /// Starts connecting and returns at once; follow with `wait_usable`.
    /// The plain `openConnection` is no use here: when the device refuses,
    /// it blocks until the radio link times out, about 20 seconds.
    fn begin_connect(&self) -> i32 {
        unsafe { msg!(i32, self.object, "openConnection:", connect_target() => Id) }
    }

    /// Removes the pairing, which also drops the connection. `remove` is a
    /// private IOBluetoothDevice method; there is no public way to unpair.
    fn unpair(&self) -> Result<(), String> {
        unsafe {
            if !msg!(bool, self.object, "respondsToSelector:", sel("remove") => Sel) {
                return Err("this macOS has no IOBluetoothDevice.remove".into());
            }
            let _ = msg!(Id, self.object, "remove");
        }
        Ok(())
    }

    /// One pairing attempt; returns the IOReturn the pairing finished with.
    fn pair_once(&self, timeout: f64, cancel: &dyn Fn() -> bool) -> i32 {
        PAIR_RESULT.store(PAIR_PENDING, Ordering::SeqCst);
        unsafe {
            let pair = msg!(Id, class("IOBluetoothDevicePair"), "pairWithDevice:", self.object => Id);
            if pair.is_null() {
                return -1;
            }
            CURRENT_PAIR.store(pair, Ordering::SeqCst);
            let delegate = msg!(Id, msg!(Id, pair_delegate_class(), "alloc"), "init");
            let _ = msg!(Id, pair, "setDelegate:", delegate => Id);
            let started = msg!(i32, pair, "start");
            if started == 0 {
                // The callback stops the run loop when the pairing ends.
                let deadline = Instant::now() + Duration::from_secs_f64(timeout);
                while PAIR_RESULT.load(Ordering::SeqCst) == PAIR_PENDING && Instant::now() < deadline && !cancel() {
                    spin(deadline.saturating_duration_since(Instant::now()).as_secs_f64().min(0.25));
                }
            }
            // The pair object does not own its delegate: detach it first, so
            // a late callback cannot reach a freed object, then free it.
            let _ = msg!(Id, pair, "setDelegate:", std::ptr::null_mut::<c_void>() => Id);
            let _ = msg!(Id, delegate, "release");
            CURRENT_PAIR.store(std::ptr::null_mut(), Ordering::SeqCst);
            if started != 0 {
                return started;
            }
            let result = PAIR_RESULT.load(Ordering::SeqCst);
            // Stop only an attempt that did not succeed. After a successful
            // pairing bluetoothd is still attaching the device as an input
            // device on the same link; stopping here drops that link, and a
            // Magic Mouse cut off at this point forgets the key it just agreed.
            if result != 0 {
                let _ = msg!(Id, pair, "stop");
            }
            result
        }
    }

    /// Starts giving the device up so the other Mac can pair with it.
    /// bluetoothd carries the unpairing out on its own time (it unplugs the
    /// HID "virtual cable" first), so follow with `is_released`.
    pub fn begin_release(&self) -> Result<(), String> {
        if self.is_paired() {
            self.unpair()?;
        }
        Ok(())
    }

    /// True once this Mac has fully let go: no pairing, no link, no driver.
    pub fn is_released(&self) -> bool {
        !self.is_paired() && !self.is_connected() && !self.is_usable()
    }

    /// Searches for nearby devices for `seconds`, as Bluetooth settings do
    /// before pairing, and says whether this device answered. The search
    /// also refreshes what this Mac knows about reaching the device, which a
    /// pairing that went unanswered may have been missing.
    fn seen_nearby(&self, seconds: f64, cancel: &dyn Fn() -> bool) -> bool {
        unsafe {
            let inquiry = msg!(
                Id,
                class("IOBluetoothDeviceInquiry"),
                "inquiryWithDelegate:",
                std::ptr::null_mut::<c_void>() => Id
            );
            if inquiry.is_null() {
                return false;
            }
            let _ = msg!(u8, inquiry, "setInquiryLength:", seconds.clamp(1.0, 10.0) as u8 => u8);
            msg!((), inquiry, "setUpdateNewDeviceNames:", false => bool);
            if msg!(i32, inquiry, "start") != 0 {
                return false;
            }
            let deadline = Instant::now() + Duration::from_secs_f64(seconds + 0.5);
            while Instant::now() < deadline && !cancel() {
                spin(0.25);
            }
            let _ = msg!(i32, inquiry, "stop");
            let found = msg!(Id, inquiry, "foundDevices");
            if found.is_null() {
                return false;
            }
            let count = msg!(usize, found, "count");
            (0..count).any(|index| {
                let device = msg!(Id, found, "objectAtIndex:", index => usize);
                normalize(&rust_string(msg!(Id, device, "addressString"))).as_deref()
                    == Some(self.address.as_str())
            })
        }
    }

    /// True when the device is attached as an input device, not merely
    /// holding a radio link.
    pub fn is_usable(&self) -> bool {
        crate::hid::is_live(&self.address)
    }

    /// Waits until the device is usable; false if `seconds` pass first.
    fn wait_usable(&self, seconds: f64, cancel: &dyn Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs_f64(seconds);
        loop {
            if self.is_usable() {
                return true;
            }
            if Instant::now() >= deadline || cancel() {
                return false;
            }
            spin(0.25);
        }
    }

    /// Pairs with the device if needed and brings it up as an input device.
    /// Keeps trying until `timeout`, because a device needs a few seconds
    /// after the other Mac released it before it accepts a new host. No step
    /// waits past the deadline.
    ///
    /// A Magic Mouse that lost its host while lying still dozes off and does
    /// not answer a pairing until it is moved. Attempts are therefore short,
    /// so a mouse woken halfway is caught at once, and `on_no_answer` is
    /// called once, after the first attempt that got no answer, so the user
    /// can be asked to move it.
    ///
    /// A pairing this Mac already has may be stale: the device keeps one
    /// host only, so pairing with the other Mac, or plugging it into that Mac
    /// by cable, voids this one without this Mac noticing. Such a device
    /// opens a link but does not attach; the pairing is then replaced.
    ///
    /// Gives up with `CANCELLED` as soon as `cancel` says so.
    pub fn take(&self, timeout: Duration, on_no_answer: &mut dyn FnMut(), cancel: &dyn Fn() -> bool) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let left = || deadline.saturating_duration_since(Instant::now()).as_secs_f64();
        let mut last_error = String::from("no time to try");
        let mut asked = false;
        while left() > 0.0 {
            if (self.is_paired() && self.is_usable()) || crate::hid::is_wired(&self.address) {
                return Ok(());
            }
            if cancel() {
                return Err(CANCELLED.into());
            }
            let already_paired = self.is_paired();
            if !already_paired {
                let result = self.pair_once(left().min(PAIR_ATTEMPT), cancel);
                if result != 0 {
                    last_error = format!("pairing failed ({})", io_return(result));
                    if result == PAIR_PENDING {
                        if !asked {
                            asked = true;
                            on_no_answer();
                        }
                        if left() > SEARCH + 1.0 && !cancel() {
                            let seen = self.seen_nearby(SEARCH, cancel);
                            eprintln!(
                                "{}: no answer to pairing; a search nearby {} it",
                                self.address,
                                if seen { "finds" } else { "does not find" }
                            );
                        }
                    }
                } else if self.wait_usable(left().min(8.0), cancel) {
                    // bluetoothd finished the connection it began with the pairing.
                    return Ok(());
                }
            }
            if self.is_paired() && left() > 0.0 && !cancel() {
                let mut result = 0;
                for _ in 0..3 {
                    result = self.begin_connect();
                    if self.wait_usable(left().min(5.0), cancel) {
                        return Ok(());
                    }
                    if cancel() {
                        return Err(CANCELLED.into());
                    }
                    if already_paired && self.is_connected() {
                        eprintln!("{}: answers, but refuses the pairing this Mac has; pairing again", self.address);
                        break;
                    }
                }
                last_error = format!(
                    "paired, but it does not come up as an input device ({})",
                    io_return(result)
                );
                // A pairing that cannot be used is stale on one side:
                // forget it so the next round pairs from scratch.
                // Wait for the unpairing to finish before pairing again, or
                // the new pairing races the old one being torn down.
                let _ = self.unpair();
                let unpaired_by = Instant::now() + Duration::from_secs_f64(left().min(3.0));
                while self.is_paired() && Instant::now() < unpaired_by {
                    spin(0.1);
                }
            }
            spin(left().min(0.7));
        }
        Err(last_error)
    }
}

fn io_return(code: i32) -> String {
    if code == PAIR_PENDING {
        "timed out".into()
    } else {
        format!("IOReturn 0x{:08x}", code as u32)
    }
}

// ---- IOBluetoothDevicePair delegate ---------------------------------------

/// Longest single pairing attempt, in seconds. A device that answers pairs
/// in one or two.
const PAIR_ATTEMPT: f64 = 6.0;

/// How long to search for a device that did not answer, in seconds.
const SEARCH: f64 = 4.0;

/// Sentinel: the pairing has not reported a result yet.
const PAIR_PENDING: i32 = i32::MIN;
static PAIR_RESULT: AtomicI32 = AtomicI32::new(PAIR_PENDING);

/// The pairing `PAIR_RESULT` belongs to. A callback from any other pairing
/// (a late one from an attempt that was given up) is ignored.
static CURRENT_PAIR: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

extern "C" fn pairing_finished(_this: Id, _cmd: Sel, sender: Id, error: i32) {
    if sender != CURRENT_PAIR.load(Ordering::SeqCst) {
        return;
    }
    PAIR_RESULT.store(error, Ordering::SeqCst);
    unsafe { CFRunLoopStop(CFRunLoopGetCurrent()) }
}

/// Keyboards and mice pair with "just works" confirmation: accept it.
extern "C" fn pairing_confirm(_this: Id, _cmd: Sel, sender: Id, _numeric_value: u32) {
    eprintln!("pairing: confirmation asked");
    unsafe {
        msg!((), sender, "replyUserConfirmation:", true => bool);
    }
}

/// A mouse that falls back to the old PIN pairing expects "0000". Without
/// an answer the pairing would hang until it times out.
extern "C" fn pairing_pin(_this: Id, _cmd: Sel, sender: Id) {
    eprintln!("pairing: PIN asked");
    let mut pin = [0u8; 16];
    pin[..4].copy_from_slice(b"0000");
    unsafe {
        msg!((), sender, "replyPINCode:PINCode:", 4usize => usize, pin.as_ptr() => *const u8);
    }
}

extern "C" fn pairing_started(_this: Id, _cmd: Sel, _sender: Id) {
    eprintln!("pairing: started");
}

extern "C" fn pairing_connecting(_this: Id, _cmd: Sel, _sender: Id) {
    eprintln!("pairing: connecting");
}

extern "C" fn pairing_connected(_this: Id, _cmd: Sel, _sender: Id) {
    eprintln!("pairing: keys agreed");
}

/// How `openConnection:` ended. Only logged: whether the device attached is
/// what counts, and `wait_usable` sees that.
extern "C" fn connection_complete(_this: Id, _cmd: Sel, _device: Id, status: i32) {
    if status != 0 {
        eprintln!("connecting: {}", io_return(status));
    }
}

/// The object told about finished connections. It lives as long as the
/// program, so a late answer always finds it.
fn connect_target() -> Id {
    static TARGET: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let existing = TARGET.load(Ordering::SeqCst);
    if !existing.is_null() {
        return existing;
    }
    unsafe {
        let name = CString::new("MonitorSwitchConnectTarget").unwrap();
        let new_class = objc_allocateClassPair(class("NSObject"), name.as_ptr(), 0);
        let types = CString::new("v@:@i").unwrap();
        class_addMethod(
            new_class,
            sel("connectionComplete:status:"),
            connection_complete as *const c_void,
            types.as_ptr(),
        );
        objc_registerClassPair(new_class);
        let target = msg!(Id, msg!(Id, new_class, "alloc"), "init");
        TARGET.store(target, Ordering::SeqCst);
        target
    }
}

fn pair_delegate_class() -> Id {
    let existing = class("MonitorSwitchPairDelegate");
    if !existing.is_null() {
        return existing;
    }
    unsafe {
        let name = CString::new("MonitorSwitchPairDelegate").unwrap();
        let new_class = objc_allocateClassPair(class("NSObject"), name.as_ptr(), 0);
        let finished_types = CString::new("v@:@i").unwrap();
        class_addMethod(
            new_class,
            sel("devicePairingFinished:error:"),
            pairing_finished as *const c_void,
            finished_types.as_ptr(),
        );
        let confirm_types = CString::new("v@:@I").unwrap();
        class_addMethod(
            new_class,
            sel("devicePairingUserConfirmationRequest:numericValue:"),
            pairing_confirm as *const c_void,
            confirm_types.as_ptr(),
        );
        let plain_types = CString::new("v@:@").unwrap();
        for (name, function) in [
            ("devicePairingPINCodeRequest:", pairing_pin as *const c_void),
            ("devicePairingStarted:", pairing_started as *const c_void),
            ("devicePairingConnecting:", pairing_connecting as *const c_void),
            ("deviceSimplePairingComplete:status:", pairing_connected as *const c_void),
        ] {
            class_addMethod(new_class, sel(name), function, plain_types.as_ptr());
        }
        objc_registerClassPair(new_class);
        new_class
    }
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn normalizes_addresses() {
        for form in ["AA:BB:CC:DD:EE:02", "aa-bb-cc-dd-ee-02", "AABBCCDDEE02"] {
            assert_eq!(normalize(form).as_deref(), Some("aa-bb-cc-dd-ee-02"));
        }
        assert_eq!(normalize("AA:BB:CC"), None);
        assert_eq!(normalize("AA:BB:CC:DD:EE:02:11"), None);
    }
}
