//! The few IOKit and CoreFoundation calls shared by the DDC and HID code:
//! walking the I/O registry and comparing a string property.

use std::ffi::{c_char, c_void, CString};

pub type CFTypeRef = *const c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_COMPARE_CASE_INSENSITIVE: u64 = 1;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFTypeRef;
    fn IOServiceGetMatchingServices(port: u32, matching: CFTypeRef, iter: *mut u32) -> i32;
    fn IOIteratorNext(iter: u32) -> u32;
    fn IOObjectRelease(obj: u32) -> i32;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: CFTypeRef,
        allocator: CFTypeRef,
        options: u32,
    ) -> CFTypeRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(alloc: CFTypeRef, s: *const c_char, encoding: u32) -> CFTypeRef;
    fn CFStringCompare(a: CFTypeRef, b: CFTypeRef, options: u64) -> isize;
    fn CFStringGetTypeID() -> usize;
    fn CFGetTypeID(obj: CFTypeRef) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(number: CFTypeRef, kind: isize, value: *mut i64) -> u8;
    pub fn CFRelease(obj: CFTypeRef);
}

/// An owned CFString, released when dropped.
struct CfString(CFTypeRef);

impl CfString {
    fn new(s: &str) -> CfString {
        let c = CString::new(s).unwrap();
        CfString(unsafe {
            CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        })
    }
}

impl Drop for CfString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) }
        }
    }
}

/// The number property `key` of a registry entry, if it has one.
pub fn number_property(entry: u32, key: &str) -> Option<i64> {
    const SINT64: isize = 4; // kCFNumberSInt64Type
    let key = CfString::new(key);
    unsafe {
        let property = IORegistryEntryCreateCFProperty(entry, key.0, std::ptr::null(), 0);
        if property.is_null() {
            return None;
        }
        let mut value = 0i64;
        let read = CFGetTypeID(property) == CFNumberGetTypeID()
            && CFNumberGetValue(property, SINT64, &mut value) != 0;
        CFRelease(property);
        read.then_some(value)
    }
}

/// Whether the string property `key` of a registry entry equals `value`,
/// ignoring case.
pub fn string_property_is(entry: u32, key: &str, value: &str) -> bool {
    property_is(entry, &CfString::new(key), &CfString::new(value))
}

fn property_is(entry: u32, key: &CfString, value: &CfString) -> bool {
    unsafe {
        let property = IORegistryEntryCreateCFProperty(entry, key.0, std::ptr::null(), 0);
        if property.is_null() {
            return false;
        }
        let matches = CFGetTypeID(property) == CFStringGetTypeID()
            && CFStringCompare(property, value.0, K_CF_COMPARE_CASE_INSENSITIVE) == 0;
        CFRelease(property);
        matches
    }
}

/// Calls `visit` with every registry entry of `class` whose string property
/// `key` equals `value` (ignoring case) until `visit` returns true. The entry
/// is only valid during the call. Returns whether `visit` returned true.
pub fn find_service(class: &str, key: &str, value: &str, mut visit: impl FnMut(u32) -> bool) -> bool {
    let class = CString::new(class).unwrap();
    let key = CfString::new(key);
    let value = CfString::new(value);
    let mut done = false;
    unsafe {
        let mut iter = 0u32;
        // kIOMainPortDefault is 0; the matching dictionary is consumed.
        if IOServiceGetMatchingServices(0, IOServiceMatching(class.as_ptr()), &mut iter) != 0 {
            return false;
        }
        loop {
            let entry = IOIteratorNext(iter);
            if entry == 0 {
                break;
            }
            if !done && property_is(entry, &key, &value) {
                done = visit(entry);
            }
            IOObjectRelease(entry);
        }
        IOObjectRelease(iter);
    }
    done
}
