//! ALSA reports several PCM names for each hardware capture endpoint. Build
//! picker entries without opening the devices or merging them by display name.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::parsers::classify_audio_device;
use crate::audio::InputTransport;
use crate::i18n::t;
use crate::microphone::{DevicePreference, InputDeviceChoice};

const ALSA_SELECTION_PREFIX: &str = "ALSA:";

pub(crate) fn alsa_selection_id(selection: &str) -> Option<&str> {
    selection.strip_prefix(ALSA_SELECTION_PREFIX)
}

pub(super) fn alsa_input_catalog(
    devices: Vec<DevicePreference>,
    cards: &str,
    pcm_inventory: &str,
    product_name: &str,
) -> Vec<InputDeviceChoice> {
    let cards: HashMap<_, _> = cards.lines().filter_map(card_info).collect();
    let resolve_card = |card: &str| cards.get(card).map_or(card, |card| card.id).to_owned();
    let find_card = |id: &str| cards.values().find(|card| card.id == id);
    // These ThinkPad E14 Gen 6 (AMD) machine types route CX11880 Analog
    // capture to their 3.5 mm combination jack, alongside a separate DMIC.
    let cx11880_headset_jack = matches!(product_name.get(..4), Some("21M3" | "21M4"));
    let mut pcms = HashMap::<_, HashMap<_, _>>::new();
    for (card, device, pcm) in pcm_inventory.lines().filter_map(pcm_info) {
        pcms.entry(resolve_card(&card.to_string()))
            .or_default()
            .insert(device, pcm);
    }
    let mut hardware = BTreeMap::<_, Vec<_>>::new();
    let mut other = Vec::new();
    let mut seen_ids = HashSet::new();
    for device in devices {
        if let Some(id) = &device.id
            && !seen_ids.insert(id.clone())
        {
            continue;
        }
        if let Some((_, card, pcm)) = device.id.as_deref().and_then(hardware_pcm) {
            let card = resolve_card(card);
            // ALSA hints can omit IOID even when a PCM only plays audio.
            if pcms
                .get(&card)
                .and_then(|devices| devices.get(&pcm))
                .is_some_and(|device| !device.captures)
            {
                continue;
            }
            hardware.entry((card, pcm)).or_default().push(device);
        } else {
            other.push(device);
        }
    }

    let mut choices = Vec::new();
    for device in other {
        let id = device.id.as_deref().unwrap_or_default();
        let system_route = is_system_route(id);
        let card = card_plugin(id).map(resolve_card);
        if card
            .as_ref()
            .and_then(|card| pcms.get(card))
            .is_some_and(|devices| devices.values().all(|device| !device.captures))
        {
            continue;
        }
        let listed = !system_route
            && id != "null"
            && !card
                .as_ref()
                .is_some_and(|card| hardware.keys().any(|(known_card, _)| known_card == card));
        let label = if system_route {
            t("System default microphone")
        } else if let Some(card) = card {
            hardware_label(&device.name, find_card(&card), None, cx11880_headset_jack)
        } else if device.name == id {
            t("Unidentified audio input")
        } else {
            alsa_input_label(&device.name)
        };
        let label = label.to_owned();
        choices.push(choice(device, Vec::new(), label, listed));
    }

    for ((card_id, pcm_id), mut aliases) in hardware {
        aliases.sort_by_key(|device| {
            let (plugin, card, _) = hardware_pcm(device.id.as_deref().unwrap()).unwrap();
            // Prefer a card identifier that survives a change in card numbers,
            // then the route that can negotiate formats through ALSA.
            (card.parse::<u32>().is_ok(), plugin != "plughw")
        });
        let device = aliases.remove(0);
        let pcm = pcms.get(&card_id).and_then(|devices| devices.get(&pcm_id));
        let label = hardware_label(
            &device.name,
            find_card(&card_id),
            pcm.map(|pcm| pcm.name),
            cx11880_headset_jack,
        );
        let label = label.to_owned();
        choices.push(choice(device, aliases, label, true));
    }

    // Distinguish identical labels without exposing ALSA card or PCM IDs.
    choices.sort_by(|left, right| left.selection.cmp(&right.selection));
    let mut name_counts = HashMap::new();
    for choice in choices.iter().filter(|choice| choice.listed) {
        *name_counts
            .entry(choice.device.name.to_lowercase())
            .or_insert(0) += 1;
    }
    let mut next_number = HashMap::new();
    for choice in choices.iter_mut().filter(|choice| choice.listed) {
        let name = &mut choice.device.name;
        let key = name.to_lowercase();
        if name_counts[&key] > 1 {
            let number = next_number.entry(key).or_insert(0);
            *number += 1;
            *name = format!("{name} {number}");
        }
    }
    choices
}

struct AlsaCard<'a> {
    id: &'a str,
    driver: &'a str,
    name: &'a str,
}

struct AlsaPcm<'a> {
    name: &'a str,
    captures: bool,
}

fn pcm_info(line: &str) -> Option<(u32, u32, AlsaPcm<'_>)> {
    // `01-00: ALC295 Analog : ALC295 Analog : playback 1 : capture 1`
    let (address, info) = line.split_once(':')?;
    let (card, device) = address.split_once('-')?;
    let mut fields = info.split(':').map(str::trim);
    let id = fields.next()?;
    let name = fields.next()?;
    let mut directions = fields.filter_map(|field| {
        let (kind, count) = field.split_once(' ')?;
        match kind {
            "playback" => Some(false),
            "capture" => Some(count.trim().parse::<u32>().ok()? > 0),
            _ => None,
        }
    });
    let captures = directions.next()? || directions.any(|captures| captures);
    Some((
        card.trim().parse().ok()?,
        device.trim().parse().ok()?,
        AlsaPcm {
            name: if name.is_empty() { id } else { name },
            captures,
        },
    ))
}

fn card_info(line: &str) -> Option<(&str, AlsaCard<'_>)> {
    // ` 2 [USB            ]: USB-Audio - Example microphone`
    let (index, rest) = line.split_once('[')?;
    let index = index.trim();
    index.parse::<u32>().ok()?;
    let (id, info) = rest.split_once("]:")?;
    let info = info.trim();
    let (driver, name) = info.split_once(" - ").unwrap_or((info, ""));
    Some((
        index,
        AlsaCard {
            id: id.trim(),
            driver,
            name,
        },
    ))
}

fn is_system_route(id: &str) -> bool {
    matches!(id, "default" | "sysdefault" | "pipewire" | "pulse" | "jack")
}

fn hardware_label<'a>(
    raw: &'a str,
    card: Option<&AlsaCard<'a>>,
    pcm_name: Option<&str>,
    cx11880_headset_jack: bool,
) -> &'a str {
    let raw = clean_name(raw);
    let (product, endpoint) = raw.split_once(", ").unwrap_or((raw, ""));
    if cx11880_headset_jack
        && card.is_some_and(|card| card.driver == "HDA-Intel")
        && pcm_name
            .unwrap_or(endpoint)
            .eq_ignore_ascii_case("CX11880 Analog")
    {
        return t("3.5 mm Microphone");
    }
    if let Some(label) = named_port(endpoint).or_else(|| pcm_name.and_then(named_port)) {
        return label;
    }
    if card.is_some_and(|card| card.driver == "USB-Audio") || endpoint == "USB Audio" {
        return card
            .and_then(|card| usb_product_name(card.name))
            .or_else(|| usb_product_name(product))
            .unwrap_or_else(|| t("USB Microphone"));
    }
    let kind = classify_audio_device(raw);
    if kind == InputTransport::BuiltIn {
        return t("Built-in Microphone");
    }
    if kind == InputTransport::Bluetooth {
        return t("Bluetooth Microphone");
    }
    if [endpoint, pcm_name.unwrap_or_default()].iter().any(|name| {
        name.eq_ignore_ascii_case("analog") || name.to_ascii_lowercase().ends_with(" analog")
    }) {
        return t("Analog Input");
    }
    // On non-USB cards an ALSA name often consists of a driver, codec, or
    // PCM identifier. Only use a separate card description supplied by ALSA.
    card.filter(|card| {
        !card.name.is_empty()
            && !card.name.eq_ignore_ascii_case(card.id)
            && !card.name.eq_ignore_ascii_case(card.driver)
            && card.driver != "HDA-Intel"
            && !card.name.contains('_')
    })
    .map_or_else(|| t("Unidentified audio input"), |card| card.name)
}

fn named_port(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "headset mic" | "headset microphone" | "headphone mic" => Some(t("Headset Microphone")),
        "line in" | "line input" => Some(t("Line Input")),
        _ => None,
    }
}

fn clean_name(raw: &str) -> &str {
    raw.trim().trim_end_matches(',').trim_end()
}

fn usb_product_name(name: &str) -> Option<&str> {
    let name = clean_name(name);
    let product = name.strip_suffix(", USB Audio").unwrap_or(name);
    (!product.is_empty()
        && !matches!(
            product.to_ascii_lowercase().as_str(),
            "usb"
                | "usb audio"
                | "usb audio device"
                | "usb pnp sound device"
                | "usb pnp audio device"
        )
        && !product.contains("CARD=")
        && !product.contains("DEV="))
    .then_some(product)
}

/// Presentation for saved or current inputs that are absent from the catalog.
/// ALSA identifiers still resolve the saved route but need no UI label.
pub(crate) fn alsa_input_label(raw: &str) -> &str {
    let name = clean_name(raw);
    if is_system_route(name)
        || matches!(
            name,
            "Default Audio Device" | "PipeWire Sound Server" | "PulseAudio Sound Server"
        )
    {
        return t("System default microphone");
    }
    if name.is_empty()
        || name.starts_with(ALSA_SELECTION_PREFIX)
        || name.starts_with("hw:")
        || name.starts_with("plughw:")
        || name.contains("CARD=")
        || name.contains("DEV=")
    {
        return t("Unidentified audio input");
    }
    if name.ends_with(", USB Audio") || name.eq_ignore_ascii_case("USB Audio") {
        return usb_product_name(name).unwrap_or_else(|| t("USB Microphone"));
    }
    if classify_audio_device(name) == InputTransport::BuiltIn
        && name.split_whitespace().count() == 1
    {
        return t("Built-in Microphone");
    }
    name
}

fn hardware_pcm(id: &str) -> Option<(&str, &str, u32)> {
    let (plugin, args) = id.split_once(':')?;
    if !matches!(plugin, "hw" | "plughw") {
        return None;
    }
    let (card, pcm) = args.split_once(',').unwrap_or((args, "0"));
    let card = card.strip_prefix("CARD=").unwrap_or(card);
    let pcm = pcm.strip_prefix("DEV=").unwrap_or(pcm).parse().ok()?;
    (!card.is_empty()).then_some((plugin, card, pcm))
}

fn card_plugin(id: &str) -> Option<&str> {
    let (plugin, args) = id.split_once(':')?;
    // ALSA's stock routes for playback, sharing, or card-wide defaults.
    if !matches!(
        plugin,
        "default" | "sysdefault" | "front" | "hdmi" | "iec958" | "dmix" | "dsnoop" | "usbstream"
    ) && !plugin.starts_with("surround")
    {
        return None;
    }
    args.split(',').next()?.strip_prefix("CARD=")
}

fn choice(
    mut device: DevicePreference,
    mut aliases: Vec<DevicePreference>,
    label: String,
    listed: bool,
) -> InputDeviceChoice {
    let selection = device.id.as_ref().map_or_else(
        || device.name.clone(),
        |id| format!("{ALSA_SELECTION_PREFIX}{id}"),
    );
    // Keep the representative's previous name available to saved settings.
    aliases.push(device.clone());
    device.name = label;
    InputDeviceChoice {
        device,
        selection,
        aliases,
        listed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(id: &str, name: &str) -> DevicePreference {
        DevicePreference {
            id: Some(id.into()),
            name: name.into(),
        }
    }

    #[test]
    fn alsa_aliases_share_a_picker_entry_and_old_preferences_still_match() {
        let usb = "ATH-M50xSTS-USB, USB Audio";
        let saved = input("hw:CARD=2,DEV=0", usb);
        let catalog = alsa_input_catalog(
            vec![
                input("hw:CARD=0,DEV=0", "acp6x,"),
                input("plughw:CARD=acp6x,DEV=0", "acp6x,"),
                input("sysdefault:CARD=acp6x", "acp6x,"),
                input("hw:CARD=Headset,DEV=0", usb),
                input("plughw:CARD=Headset,DEV=0", usb),
                saved.clone(),
                input("plughw:2,0", usb),
                input("default:CARD=Headset", usb),
                input("front:CARD=Headset,DEV=0", usb),
                input("dsnoop:CARD=Headset,DEV=0", usb),
                input("default", "Default Audio Device"),
                input("pipewire", "PipeWire Sound Server"),
            ],
            " 0 [acp6x          ]: acp6x - acp6x\n 2 [Headset        ]: USB-Audio - ATH-M50xSTS-USB\n",
            "00-00: DMIC : Digital Microphone : capture 1\n02-00: USB Audio : USB Audio : playback 1 : capture 1\n",
            "",
        );
        let listed: Vec<_> = catalog.iter().filter(|choice| choice.listed).collect();
        assert_eq!(listed.len(), 2);
        let headset = listed
            .iter()
            .find(|choice| choice.matches_preference(&saved))
            .unwrap();
        assert_eq!(headset.device.name, "ATH-M50xSTS-USB");
        assert_eq!(
            alsa_selection_id(&headset.selection),
            Some("plughw:CARD=Headset,DEV=0")
        );
        assert!(headset.matches_selection(usb));
        assert!(
            listed
                .iter()
                .any(|choice| choice.device.name == t("Built-in Microphone"))
        );
        assert!(
            catalog
                .iter()
                .any(|choice| choice.matches_selection("PipeWire Sound Server"))
        );
    }

    #[test]
    fn distinct_cards_and_pcms_keep_distinct_choices_even_with_the_same_name() {
        let catalog = alsa_input_catalog(
            vec![
                input("hw:CARD=USB,DEV=0", "Example microphone, USB Audio"),
                input("hw:CARD=USB,DEV=1", "Example microphone, USB Audio"),
                input("hw:CARD=USB_1,DEV=0", "Example microphone, USB Audio"),
                input("my_voice_filter", "Voice filter"),
            ],
            "",
            "",
            "",
        );
        assert!(catalog.iter().all(|choice| choice.listed));
        assert_eq!(
            catalog
                .iter()
                .map(|choice| choice.device.name.as_str())
                .collect::<Vec<_>>(),
            [
                "Example microphone 1",
                "Example microphone 2",
                "Example microphone 3",
                "Voice filter",
            ]
        );
        assert_eq!(
            catalog
                .iter()
                .map(|choice| &choice.selection)
                .collect::<HashSet<_>>()
                .len(),
            4
        );
    }

    #[test]
    fn hardware_labels_use_the_product_or_a_plain_microphone_name() {
        let catalog = alsa_input_catalog(
            vec![
                input("hw:CARD=Mic,DEV=0", "USB Audio, USB Audio"),
                input("hw:CARD=Generic,DEV=0", "USB AUDIO, USB Audio"),
                input("hw:CARD=PCH,DEV=0", "HDA Intel PCH, ALC295 Analog"),
                input("hw:CARD=PCH,DEV=2", "HDA Intel PCH, Headset Mic"),
                input("hw:CARD=Codec,DEV=0", "snd_soc_codec, codec-capture-dai"),
                input(
                    "sysdefault:CARD=Other",
                    "snd_other_codec, other-capture-dai",
                ),
            ],
            " 0 [Mic            ]: USB-Audio - Desk Mic\n 1 [Generic        ]: USB-Audio - USB Audio\n 2 [PCH            ]: HDA-Intel - HDA Intel PCH\n 3 [Codec          ]: snd_soc_codec - snd_soc_codec\n",
            "",
            "",
        );
        assert_eq!(
            catalog
                .iter()
                .map(|choice| choice.device.name.clone())
                .collect::<Vec<_>>(),
            [
                format!("{} 1", t("Unidentified audio input")),
                t("USB Microphone").into(),
                "Desk Mic".into(),
                t("Analog Input").into(),
                t("Headset Microphone").into(),
                format!("{} 2", t("Unidentified audio input")),
            ]
        );
        assert_eq!(
            alsa_input_label("ALSA:hw:CARD=PCH,DEV=0"),
            t("Unidentified audio input")
        );
        assert_eq!(alsa_input_label("acp6x,"), t("Built-in Microphone"));
        assert_eq!(
            alsa_input_label("Default Audio Device"),
            t("System default microphone")
        );
    }

    #[test]
    fn thinkpad_capture_inventory_labels_its_confirmed_3_5_mm_microphone() {
        let devices = vec![
            input("hw:CARD=Generic,DEV=3", "HD-Audio Generic, HDMI 0"),
            input("plughw:CARD=0,DEV=7", "HDMI 1"),
            input("default:CARD=Generic", "HD-Audio Generic"),
            input("sysdefault:CARD=Generic", "HD-Audio Generic"),
            input("hw:CARD=1,DEV=0", "HD-Audio Generic, CX11880 Analog"),
            input("plughw:CARD=Generic_1,DEV=0", "HD-Audio Generic"),
            input("default:CARD=Generic_1", "HD-Audio Generic"),
            input("hw:CARD=acp6x,DEV=0", "acp6x,"),
            input("hw:CARD=ATHM50xSTSUSB,DEV=0", "ATH-M50xSTS-USB, USB Audio"),
        ];
        let cards = concat!(
            " 0 [Generic        ]: HDA-Intel - HD-Audio Generic\n",
            " 1 [Generic_1      ]: HDA-Intel - HD-Audio Generic\n",
            " 2 [acp6x          ]: acp6x - acp6x\n",
            " 3 [ATHM50xSTSUSB   ]: USB-Audio - ATH-M50xSTS-USB\n",
        );
        let pcms = concat!(
            "00-03: HDMI 0 : HDMI 0 : playback 1\n",
            "00-07: HDMI 1 : HDMI 1 : playback 1\n",
            "00-08: HDMI 2 : HDMI 2 : playback 1\n",
            "01-00: CX11880 Analog : CX11880 Analog : playback 1 : capture 1\n",
            "02-00: DMIC capture dmic-hifi-0 :  : capture 1\n",
            "03-00: USB Audio : USB Audio : playback 1 : capture 1\n",
        );
        for (product, label) in [
            ("21M4TEST", t("3.5 mm Microphone")),
            ("", t("Analog Input")),
        ] {
            let catalog = alsa_input_catalog(devices.clone(), cards, pcms, product);
            assert_eq!(
                catalog
                    .iter()
                    .filter(|choice| choice.listed)
                    .map(|choice| (choice.selection.as_str(), choice.device.name.as_str()))
                    .collect::<Vec<_>>(),
                [
                    ("ALSA:hw:CARD=ATHM50xSTSUSB,DEV=0", "ATH-M50xSTS-USB"),
                    ("ALSA:hw:CARD=acp6x,DEV=0", t("Built-in Microphone")),
                    ("ALSA:plughw:CARD=Generic_1,DEV=0", label),
                ],
            );
            assert_eq!(
                catalog.len(),
                4,
                "only the analog card's default alias stays hidden"
            );
        }
    }
}
