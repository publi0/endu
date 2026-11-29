//! How a capture endpoint is attached, from the device path of the adapter
//! its topology connects to (`IConnector::GetDeviceIdConnectedTo`), such as
//! `{2}.\\?\hdaudio#func_01&ven_10ec…` or `{2}.\\?\bthhfenum#…`. Pure, so
//! the macOS test suite runs it too.

/// The bus of the adapter behind a capture endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bus {
    /// A Bluetooth headset, whose microphone forces the call profile.
    Bluetooth,
    /// A software device (virtual cables, broadcast filters, streaming).
    Virtual,
    /// The computer's own audio hardware: built-in microphones and jacks.
    Internal,
    /// USB and anything else plugged in.
    External,
}

/// Classifies an adapter device path. Unknown paths are `External`, which
/// automatic selection treats like any other plugged-in microphone.
pub fn classify(adapter: &str) -> Bus {
    let path = adapter.to_ascii_lowercase();
    // Drop the `{n}.` topology prefix and the `\\?\` device-path prefix.
    let path = path.split_once('.').map_or(path.as_str(), |(head, rest)| {
        if head.starts_with('{') { rest } else { &path }
    });
    let path = path.trim_start_matches(r"\\?\");
    let enumerator = path.split(['#', '\\']).next().unwrap_or_default();
    match enumerator {
        "bthenum" | "bthhfenum" | "bthledevice" | "bthle" => Bus::Bluetooth,
        "root" | "swd" | "sw" => Bus::Virtual,
        "hdaudio" | "intelaudio" | "acpi" | "acp" | "acpaudio" | "pci" | "amdaudio" | "sndwire"
        | "soundwire" => Bus::Internal,
        _ => Bus::External,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapters_are_classified_by_their_enumerator() {
        let cases = [
            (
                r"{2}.\\?\hdaudio#func_01&ven_10ec&dev_0257&subsys_17aa2234&rev_1000#4&1#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\elineinwave",
                Bus::Internal,
            ),
            (
                r"{2}.\\?\INTELAUDIO#DSP&VEN_8086&DEV_A0C8#5&2#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\micarray1",
                Bus::Internal,
            ),
            (
                r"{2}.\\?\ACP#DEVTYPE_0001&DEVREV_0001&VEN_1022#5&3#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\micarray",
                Bus::Internal,
            ),
            (
                r"{2}.\\?\bthhfenum#{0000111e-0000-1000-8000-00805f9b34fb}_vid&0002#8&3#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\bthhfaudio",
                Bus::Bluetooth,
            ),
            (
                r"{2}.\\?\BTHENUM#{0000110b-0000-1000-8000-00805f9b34fb}#7&1#{6994ad04}\ewave",
                Bus::Bluetooth,
            ),
            (
                r"{2}.\\?\usb#vid_046d&pid_0a8f&mi_00#7&2#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\global",
                Bus::External,
            ),
            (
                r"{2}.\\?\root#media#0000#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\vbaudiovacwave",
                Bus::Virtual,
            ),
            (
                r"{2}.\\?\swd#mmdevapi#{0.0.1.00000000}.{guid}#{2eef81be}",
                Bus::Virtual,
            ),
            ("", Bus::External),
            ("garbage", Bus::External),
        ];
        for (path, bus) in cases {
            assert_eq!(classify(path), bus, "{path}");
        }
    }
}
