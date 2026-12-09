//! macOS output primitives: the general pasteboard (snapshot, write,
//! restore), Command-V, Return and typed text posted to one process, and
//! the Chromium 155/156 clipboard race that makes typing safer there. The
//! orchestration lives in the portable `paste` module.

use std::ffi::{c_char, c_void};
use std::fs;
use std::ops::RangeInclusive;
use std::path::Path;
use std::ptr;
use std::time::{Duration, Instant};

use color_eyre::eyre::{Result, eyre};
use objc2::rc::Retained;
#[cfg(test)]
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
#[cfg(test)]
use objc2_app_kit::{NSPasteboardItem, NSPasteboardWriting};
#[cfg(test)]
use objc2_foundation::NSArray;
use objc2_foundation::NSString;

use crate::platform::keyboard;

/// Caps for the pre-paste clipboard snapshot. The pasteboard is user- and
/// app-controlled, so neither its shape nor its size is trusted: a hostile
/// item must not balloon Hex's memory or stall the paste.
const MAX_CLIPBOARD_ITEMS: usize = 16;
const MAX_FLAVOR_BYTES: usize = 8 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
const CAPTURE_DEADLINE: Duration = Duration::from_millis(400);

/// Every item and format the pasteboard held, to put back after the paste.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClipboardSnapshot {
    items: Vec<Vec<ClipboardFlavor>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ClipboardFlavor {
    data_type: String,
    data: Vec<u8>,
    flags: u32,
}

type PasteboardRef = *const c_void;
type PasteboardItemId = *mut c_void;
type CfTypeRef = *const c_void;
type CfStringRef = *const c_void;
type CfArrayRef = *const c_void;
type CfDataRef = *const c_void;

const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const BAD_PASTEBOARD_FLAVOR: i32 = -25133;
const DUPLICATE_PASTEBOARD_FLAVOR: i32 = -25134;
const SYSTEM_TRANSLATED_FLAVOR: u32 = 1 << 8;
/// Chromium 155 and 156 on macOS can drop a Command-V that races their own
/// pasteboard change notification, however long Endu waits first. The bug
/// arrived with Chromium CL 8217390 and is fixed by CL 8503629 in 157.
const CLIPBOARD_RACE_CHROMIUM: RangeInclusive<u32> = 155..=156;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn PasteboardCreate(name: CfStringRef, pasteboard: *mut PasteboardRef) -> i32;
    fn PasteboardSynchronize(pasteboard: PasteboardRef) -> u32;
    fn PasteboardClear(pasteboard: PasteboardRef) -> i32;
    fn PasteboardGetItemCount(pasteboard: PasteboardRef, count: *mut usize) -> i32;
    fn PasteboardGetItemIdentifier(
        pasteboard: PasteboardRef,
        index: isize,
        item: *mut PasteboardItemId,
    ) -> i32;
    fn PasteboardCopyItemFlavors(
        pasteboard: PasteboardRef,
        item: PasteboardItemId,
        flavors: *mut CfArrayRef,
    ) -> i32;
    fn PasteboardGetItemFlavorFlags(
        pasteboard: PasteboardRef,
        item: PasteboardItemId,
        flavor: CfStringRef,
        flags: *mut u32,
    ) -> i32;
    fn PasteboardCopyItemFlavorData(
        pasteboard: PasteboardRef,
        item: PasteboardItemId,
        flavor: CfStringRef,
        data: *mut CfDataRef,
    ) -> i32;
    fn PasteboardPutItemFlavor(
        pasteboard: PasteboardRef,
        item: PasteboardItemId,
        flavor: CfStringRef,
        data: CfDataRef,
        flags: u32,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(array: CfArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CfArrayRef, index: isize) -> *const c_void;
    fn CFDataCreate(allocator: *const c_void, bytes: *const u8, length: isize) -> CfDataRef;
    fn CFDataGetBytePtr(data: CfDataRef) -> *const u8;
    fn CFDataGetLength(data: CfDataRef) -> isize;
    fn CFStringGetLength(value: CfStringRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        value: CfStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> bool;
    fn CFStringCreateWithBytes(
        allocator: *const c_void,
        bytes: *const u8,
        length: isize,
        encoding: u32,
        is_external_representation: u8,
    ) -> CfStringRef;
    fn CFRelease(value: CfTypeRef);
}

struct PasteboardHandle(PasteboardRef);

impl Drop for PasteboardHandle {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

/// The general pasteboard.
pub struct Clipboard(Retained<NSPasteboard>);

impl Clipboard {
    pub fn system() -> Self {
        Self(NSPasteboard::generalPasteboard())
    }

    /// Advances on every write by anyone.
    pub fn change_count(&self) -> isize {
        self.0.changeCount()
    }

    pub fn capture(&self) -> Result<ClipboardSnapshot> {
        capture_clipboard(&self.0)
    }

    pub fn write_text(&self, text: &str) -> Result<()> {
        write_clipboard_text(&self.0, text)
    }

    pub fn restore(&self, snapshot: &ClipboardSnapshot) -> Result<()> {
        restore_clipboard(&self.0, snapshot)
    }
}

/// Command-V, posted to `pid` only.
pub fn can_inject() -> bool {
    true
}

pub fn post_paste(pid: i32) -> Result<()> {
    keyboard::post_command_to_pid('v', pid)
}

pub fn post_return(pid: i32) -> Result<()> {
    keyboard::post_return_to_pid(pid)
}

pub fn type_text(text: &str, pid: i32) -> Result<()> {
    keyboard::type_text_to_pid(text, pid)
}

/// Whether output into the app installed at `bundle` is typed instead of
/// pasted: it embeds a Chromium with the clipboard race.
pub fn types_instead_of_pasting(bundle: &Path) -> bool {
    has_clipboard_race(bundle)
}

/// Whether the app at `bundle` embeds a Chromium 155 or 156 framework. Every
/// version found counts, so a browser that has staged an update before
/// relaunching is covered whichever version is running; typing works in any
/// version, so the wrong guess there costs nothing.
fn has_clipboard_race(bundle: &Path) -> bool {
    chromium_major_versions(bundle).any(|major| CLIPBOARD_RACE_CHROMIUM.contains(&major))
}

/// Chromium browsers (Chrome, Brave, Edge, Chromium itself and most forks)
/// ship `Contents/Frameworks/<Name> Framework.framework/Versions/
/// <major>.<minor>.<build>.<patch>/`. Electron's `Versions/A` has no version.
fn chromium_major_versions(bundle: &Path) -> impl Iterator<Item = u32> {
    fs::read_dir(bundle.join("Contents/Frameworks"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|framework| {
            framework
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with("Framework.framework"))
        })
        .flat_map(|framework| fs::read_dir(framework.path().join("Versions")).into_iter())
        .flatten()
        .flatten()
        .filter_map(|version| chromium_major_version(version.file_name().to_str()?))
}

fn chromium_major_version(version: &str) -> Option<u32> {
    let components = version
        .split('.')
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    match components[..] {
        [major, _, _, _] => Some(major),
        _ => None,
    }
}

fn capture_clipboard(clipboard: &NSPasteboard) -> Result<ClipboardSnapshot> {
    let capture_started = Instant::now();
    let capture_deadline = capture_started + CAPTURE_DEADLINE;
    let mut snapshot_bytes = 0usize;
    let pasteboard = create_pasteboard(&clipboard.name())?;
    unsafe { PasteboardSynchronize(pasteboard.0) };
    let mut item_count = 0;
    check_status(
        unsafe { PasteboardGetItemCount(pasteboard.0, &mut item_count) },
        "count clipboard items",
    )?;
    if item_count > MAX_CLIPBOARD_ITEMS {
        return Err(eyre!(
            "clipboard holds {item_count} items; refusing to snapshot more than {MAX_CLIPBOARD_ITEMS}"
        ));
    }
    let mut items = Vec::with_capacity(item_count);
    for index in 1..=item_count {
        let mut item = ptr::null_mut();
        check_status(
            unsafe { PasteboardGetItemIdentifier(pasteboard.0, index as isize, &mut item) },
            "identify a clipboard item",
        )?;
        let mut flavors = ptr::null();
        check_status(
            unsafe { PasteboardCopyItemFlavors(pasteboard.0, item, &mut flavors) },
            "list clipboard formats",
        )?;
        if flavors.is_null() {
            return Err(eyre!("could not list clipboard formats"));
        }
        let flavor_count = unsafe { CFArrayGetCount(flavors) };
        let has_authoritative_flavor = (0..flavor_count).any(|flavor_index| {
            let flavor = unsafe { CFArrayGetValueAtIndex(flavors, flavor_index) };
            if flavor.is_null() {
                return false;
            }
            let mut flags = 0;
            (unsafe { PasteboardGetItemFlavorFlags(pasteboard.0, item, flavor, &mut flags) }) == 0
                && flags & SYSTEM_TRANSLATED_FLAVOR == 0
        });
        let ephemeral = (0..flavor_count).any(|flavor_index| {
            let flavor = unsafe { CFArrayGetValueAtIndex(flavors, flavor_index) };
            !flavor.is_null()
                && cf_string(flavor).is_ok_and(|data_type| is_ephemeral_marker(&data_type))
        });
        if ephemeral {
            tracing::debug!("skipping concealed/transient clipboard item");
            unsafe { CFRelease(flavors) };
            items.push(Vec::new());
            continue;
        }
        let result = (0..flavor_count)
            .map(|flavor_index| {
                let flavor = unsafe { CFArrayGetValueAtIndex(flavors, flavor_index) };
                if flavor.is_null() {
                    return Err(eyre!("clipboard format was unavailable"));
                }
                let data_type = cf_string(flavor)?;
                let mut flags = 0;
                check_status(
                    unsafe { PasteboardGetItemFlavorFlags(pasteboard.0, item, flavor, &mut flags) },
                    "inspect clipboard format",
                )?;
                if !should_preserve_flavor(flags, has_authoritative_flavor) {
                    tracing::debug!(%data_type, "skipping synthesized clipboard format");
                    return Ok(None);
                }
                if Instant::now() >= capture_deadline {
                    return Err(eyre!("clipboard snapshot exceeded its deadline"));
                }
                let mut data = ptr::null();
                let flavor_started = Instant::now();
                let status =
                    unsafe { PasteboardCopyItemFlavorData(pasteboard.0, item, flavor, &mut data) };
                let flavor_ms = flavor_started.elapsed().as_millis();
                if flavor_ms >= 100 {
                    tracing::warn!(%data_type, flavor_ms, "clipboard format was slow to materialize");
                }
                if status == BAD_PASTEBOARD_FLAVOR {
                    tracing::debug!(%data_type, "skipping unavailable clipboard format");
                    return Ok(None);
                }
                check_status(status, "preserve clipboard format")?;
                if data.is_null() {
                    return Err(eyre!("clipboard format data was unavailable"));
                }
                let data = CfDataHandle(data);
                let length = cf_data_len(data.0)?;
                let Some(next_total) = try_reserve_snapshot_bytes(snapshot_bytes, length) else {
                    tracing::warn!(
                        %data_type,
                        bytes = length,
                        "clipboard format exceeded the preservation cap"
                    );
                    return Ok(None);
                };
                let bytes = cf_data_bytes(data.0, length)?;
                snapshot_bytes = next_total;
                if Instant::now() >= capture_deadline {
                    return Err(eyre!("clipboard snapshot exceeded its deadline"));
                }
                Ok(Some(ClipboardFlavor {
                    data_type,
                    data: bytes,
                    flags: flags & 0x0f,
                }))
            })
            .collect::<Result<Vec<_>>>();
        unsafe { CFRelease(flavors) };
        items.push(result?.into_iter().flatten().collect());
    }
    let capture_ms = capture_started.elapsed().as_millis();
    if capture_ms >= 100 {
        tracing::warn!(capture_ms, item_count, "clipboard snapshot was slow");
    }
    Ok(ClipboardSnapshot { items })
}

fn should_preserve_flavor(flags: u32, has_authoritative_flavor: bool) -> bool {
    !has_authoritative_flavor || flags & SYSTEM_TRANSLATED_FLAVOR == 0
}

/// Password managers mark auto-clearing copies with these marker flavors.
/// Preserving and later restoring such an item would resurrect a secret its
/// owner already cleared, so marked items are never captured at all.
fn is_ephemeral_marker(data_type: &str) -> bool {
    matches!(
        data_type,
        "org.nspasteboard.ConcealedType" | "org.nspasteboard.TransientType"
    )
}

fn write_clipboard_text(clipboard: &NSPasteboard, text: &str) -> Result<()> {
    clipboard.clearContents();
    let text = NSString::from_str(text);
    let data_type = unsafe { NSPasteboardTypeString };
    clipboard
        .setString_forType(&text, data_type)
        .then_some(())
        .ok_or_else(|| eyre!("could not write the transcript to the clipboard"))
}

fn restore_clipboard(clipboard: &NSPasteboard, snapshot: &ClipboardSnapshot) -> Result<()> {
    let pasteboard = create_pasteboard(&clipboard.name())?;
    unsafe { PasteboardSynchronize(pasteboard.0) };
    check_status(
        unsafe { PasteboardClear(pasteboard.0) },
        "clear the clipboard",
    )?;
    for (item_index, item) in snapshot.items.iter().enumerate() {
        let item_id = (item_index + 1) as PasteboardItemId;
        for flavor in item {
            let data_type = cf_string_create(&flavor.data_type)?;
            let data = unsafe {
                CFDataCreate(
                    ptr::null(),
                    flavor.data.as_ptr(),
                    flavor.data.len() as isize,
                )
            };
            if data.is_null() {
                unsafe { CFRelease(data_type) };
                return Err(eyre!("could not encode a clipboard format"));
            }
            let status = unsafe {
                PasteboardPutItemFlavor(pasteboard.0, item_id, data_type, data, flavor.flags)
            };
            unsafe {
                CFRelease(data);
                CFRelease(data_type);
            }
            if status == DUPLICATE_PASTEBOARD_FLAVOR {
                tracing::debug!(data_type = %flavor.data_type, "skipping synthesized clipboard format");
                continue;
            }
            check_status(status, "restore clipboard format")?;
        }
    }
    Ok(())
}

#[cfg(test)]
fn write_items(clipboard: &NSPasteboard, items: Vec<Retained<NSPasteboardItem>>) -> Result<()> {
    let objects = items
        .iter()
        .map(|item| ProtocolObject::from_ref(&**item))
        .collect::<Vec<&ProtocolObject<dyn NSPasteboardWriting>>>();
    let objects = NSArray::from_slice(&objects);
    clipboard
        .writeObjects(&objects)
        .then_some(())
        .ok_or_else(|| eyre!("could not restore the clipboard"))
}

fn create_pasteboard(name: &NSString) -> Result<PasteboardHandle> {
    let mut pasteboard = ptr::null();
    check_status(
        unsafe { PasteboardCreate((name as *const NSString).cast(), &mut pasteboard) },
        "open the clipboard",
    )?;
    (!pasteboard.is_null())
        .then_some(PasteboardHandle(pasteboard))
        .ok_or_else(|| eyre!("could not open the clipboard"))
}

fn check_status(status: i32, action: &str) -> Result<()> {
    (status == 0)
        .then_some(())
        .ok_or_else(|| eyre!("could not {action} (status {status})"))
}

fn cf_string_create(value: &str) -> Result<CfStringRef> {
    let value = unsafe {
        CFStringCreateWithBytes(
            ptr::null(),
            value.as_ptr(),
            value.len() as isize,
            CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    (!value.is_null())
        .then_some(value)
        .ok_or_else(|| eyre!("could not encode a clipboard format name"))
}

fn cf_string(value: CfStringRef) -> Result<String> {
    let length = unsafe { CFStringGetLength(value) };
    let capacity = unsafe { CFStringGetMaximumSizeForEncoding(length, CF_STRING_ENCODING_UTF8) }
        .saturating_add(1);
    let mut bytes = vec![0; capacity as usize];
    if !unsafe {
        CFStringGetCString(
            value,
            bytes.as_mut_ptr().cast(),
            capacity,
            CF_STRING_ENCODING_UTF8,
        )
    } {
        return Err(eyre!("could not decode a clipboard format name"));
    }
    let length = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8(bytes[..length].to_vec()).map_err(Into::into)
}

struct CfDataHandle(CfDataRef);

impl Drop for CfDataHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

fn try_reserve_snapshot_bytes(current: usize, flavor_len: usize) -> Option<usize> {
    if flavor_len > MAX_FLAVOR_BYTES {
        return None;
    }
    let next = current.checked_add(flavor_len)?;
    (next <= MAX_SNAPSHOT_BYTES).then_some(next)
}

fn cf_data_len(value: CfDataRef) -> Result<usize> {
    let length = unsafe { CFDataGetLength(value) };
    if length < 0 {
        return Err(eyre!("clipboard format had an invalid length"));
    }
    Ok(length as usize)
}

fn cf_data_bytes(value: CfDataRef, length: usize) -> Result<Vec<u8>> {
    if length == 0 {
        return Ok(Vec::new());
    }
    let bytes = unsafe { CFDataGetBytePtr(value) };
    if bytes.is_null() {
        return Err(eyre!("clipboard format data was unavailable"));
    }
    Ok(unsafe { std::slice::from_raw_parts(bytes, length) }.to_vec())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::paste::Paster;
    use crate::suppression::InputActivity;
    use objc2_foundation::NSData;

    static PASTEBOARD_TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn detects_the_chromium_major_version_from_the_bundle_framework() {
        let root = std::env::temp_dir().join(format!(
            "endu-chromium-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let bundle = |name: &str, frameworks: &[(&str, &[&str])]| {
            let bundle = root.join(name);
            for (framework, versions) in frameworks {
                for version in *versions {
                    fs::create_dir_all(
                        bundle
                            .join("Contents/Frameworks")
                            .join(framework)
                            .join("Versions")
                            .join(version),
                    )
                    .unwrap();
                }
            }
            fs::create_dir_all(bundle.join("Contents")).unwrap();
            bundle
        };

        let chrome = bundle(
            "Google Chrome.app",
            &[("Google Chrome Framework.framework", &["155.0.8059.40"])],
        );
        let helium = bundle(
            "Helium.app",
            &[("Helium Framework.framework", &["156.0.8078.48"])],
        );
        let staged = bundle(
            "Brave Browser.app",
            &[(
                "Brave Browser Framework.framework",
                &["156.1.88.10", "157.1.89.2"],
            )],
        );
        let fixed = bundle(
            "Microsoft Edge.app",
            &[("Microsoft Edge Framework.framework", &["157.0.8103.15"])],
        );
        let older = bundle(
            "Chromium.app",
            &[("Chromium Framework.framework", &["154.0.7999.1"])],
        );
        let electron = bundle(
            "Slack.app",
            &[
                ("Electron Framework.framework", &["A", "Current"]),
                ("Squirrel.framework", &["155.0.0.0"]),
            ],
        );
        let safari = bundle("Safari.app", &[]);

        assert_eq!(chromium_major_versions(&chrome).collect::<Vec<_>>(), [155]);
        let mut staged_versions = chromium_major_versions(&staged).collect::<Vec<_>>();
        staged_versions.sort_unstable();
        assert_eq!(staged_versions, [156, 157]);
        for affected in [&chrome, &helium, &staged] {
            assert!(has_clipboard_race(affected), "{}", affected.display());
        }
        for unaffected in [
            &fixed,
            &older,
            &electron,
            &safari,
            &root.join("Missing.app"),
        ] {
            assert!(!has_clipboard_race(unaffected), "{}", unaffected.display());
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn chromium_versions_need_four_numeric_components() {
        assert_eq!(chromium_major_version("155.0.8059.84"), Some(155));
        assert_eq!(chromium_major_version("156.1.88.10"), Some(156));
        for version in [
            "A",
            "Current",
            "155",
            "155.0.8059",
            "155.0.8059.84.1",
            "155.0.x.1",
        ] {
            assert_eq!(chromium_major_version(version), None, "{version}");
        }
    }

    #[test]
    fn clipboard_snapshot_preserves_multiple_items_and_formats() {
        let _test = PASTEBOARD_TEST.lock().unwrap();
        let clipboard = NSPasteboard::pasteboardWithUniqueName();
        let expected = [
            vec![
                ("com.hex.fixture.text", b"text".to_vec()),
                ("com.hex.fixture.rich", b"rich text".to_vec()),
            ],
            vec![("com.hex.fixture.image", vec![1, 2, 3, 4])],
        ];
        let items = expected
            .iter()
            .map(|types| {
                let item = NSPasteboardItem::new();
                for (data_type, bytes) in types {
                    assert!(item.setData_forType(
                        &NSData::with_bytes(bytes),
                        &NSString::from_str(data_type)
                    ));
                }
                item
            })
            .collect();
        write_items(&clipboard, items).unwrap();
        let snapshot = capture_clipboard(&clipboard).unwrap();

        clipboard.clearContents();
        restore_clipboard(&clipboard, &snapshot).unwrap();

        assert_eq!(capture_clipboard(&clipboard).unwrap(), snapshot);
    }

    #[test]
    fn eager_clipboard_capture_refreshes_a_stale_snapshot() {
        let _test = PASTEBOARD_TEST.lock().unwrap();
        let clipboard = NSPasteboard::pasteboardWithUniqueName();
        let item = NSPasteboardItem::new();
        assert!(item.setData_forType(
            &NSData::with_bytes(b"first"),
            &NSString::from_str("com.hex.fixture.first")
        ));
        clipboard.clearContents();
        write_items(&clipboard, vec![item]).unwrap();
        let mut paster =
            Paster::with_clipboard(Clipboard(clipboard.clone()), InputActivity::default());
        paster.prepare();
        let first_change_count = paster.prepared().unwrap().0;

        let item = NSPasteboardItem::new();
        assert!(item.setData_forType(
            &NSData::with_bytes(b"second"),
            &NSString::from_str("com.hex.fixture.second")
        ));
        clipboard.clearContents();
        write_items(&clipboard, vec![item]).unwrap();
        paster.prepare();
        let (change_count, snapshot) = paster.prepared().unwrap();

        assert_ne!(change_count, first_change_count);
        assert_eq!(*snapshot, capture_clipboard(&clipboard).unwrap());
    }

    #[test]
    fn concealed_and_transient_items_are_never_preserved() {
        let _test = PASTEBOARD_TEST.lock().unwrap();
        for marker in [
            "org.nspasteboard.ConcealedType",
            "org.nspasteboard.TransientType",
        ] {
            let clipboard = NSPasteboard::pasteboardWithUniqueName();
            let item = NSPasteboardItem::new();
            assert!(item.setData_forType(
                &NSData::with_bytes(b"hunter2-secret"),
                &NSString::from_str("public.utf8-plain-text")
            ));
            assert!(item.setData_forType(&NSData::with_bytes(b""), &NSString::from_str(marker)));
            clipboard.clearContents();
            write_items(&clipboard, vec![item]).unwrap();

            let snapshot = capture_clipboard(&clipboard).unwrap();
            assert!(
                snapshot
                    .items
                    .iter()
                    .flatten()
                    .all(|flavor| flavor.data != b"hunter2-secret"),
                "{marker} secret must not be captured for restore"
            );
        }
    }

    #[test]
    fn skips_regenerable_system_translations() {
        assert!(!should_preserve_flavor(SYSTEM_TRANSLATED_FLAVOR, true));
        assert!(should_preserve_flavor(0, true));
        assert!(should_preserve_flavor(SYSTEM_TRANSLATED_FLAVOR, false));
    }

    /// A valid 1×1 transparent PNG.
    const ONE_PIXEL_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn image_snapshot_keeps_its_authoritative_format() {
        let _test = PASTEBOARD_TEST.lock().unwrap();
        let clipboard = NSPasteboard::pasteboardWithUniqueName();
        let item = NSPasteboardItem::new();
        assert!(item.setData_forType(
            &NSData::with_bytes(ONE_PIXEL_PNG),
            &NSString::from_str("public.png")
        ));
        clipboard.clearContents();
        write_items(&clipboard, vec![item]).unwrap();

        let snapshot = capture_clipboard(&clipboard).unwrap();
        assert_eq!(
            snapshot
                .items
                .iter()
                .flatten()
                .map(|flavor| flavor.data_type.as_str())
                .collect::<Vec<_>>(),
            vec!["public.png"]
        );
        clipboard.clearContents();
        restore_clipboard(&clipboard, &snapshot).unwrap();
        assert_eq!(capture_clipboard(&clipboard).unwrap(), snapshot);
    }

    #[test]
    fn oversized_flavor_does_not_poison_snapshot_budget() {
        let mut total = 0usize;
        // Oversized flavor is rejected and leaves `total` unchanged.
        assert_eq!(
            try_reserve_snapshot_bytes(total, MAX_FLAVOR_BYTES + 1),
            None
        );
        // A normal flavor right after still fits cleanly.
        total = try_reserve_snapshot_bytes(total, 128).unwrap();
        assert_eq!(total, 128);
        // Overflowing the snapshot total is also rejected without poisoning.
        assert_eq!(
            try_reserve_snapshot_bytes(MAX_SNAPSHOT_BYTES - 64, 128),
            None
        );
        assert_eq!(
            try_reserve_snapshot_bytes(MAX_SNAPSHOT_BYTES - 64, 64),
            Some(MAX_SNAPSHOT_BYTES)
        );
    }
}
