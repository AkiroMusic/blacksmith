//! Ableton Live sets (`.als`) for 检查工程: gzip-compressed XML, checked like
//! FL projects (`check.rs` types) against Live's plugin library (`library.rs`,
//! from Live's own database, `livedb.rs`).
//!
//! A plugin is a `<PluginDevice>` whose `<PluginDesc>` holds one of
//! - `<VstPluginInfo>`: `<UniqueId Value>` (VST2 unique ID, decimal), `<PlugName>`, `<Path>`;
//!   state in `<Preset><VstPreset><Buffer>`.
//! - `<Vst3PluginInfo>`: `<Name>`, `<Uid><Fields.0..3>` — the FUID as four
//!   big-endian 32-bit words written as signed decimals (`ABCDEF01` → -1412567295).
//!   `<Preset><Vst3Preset>` repeats the `<Uid>`; state in `<ProcessorState>`.
//! Sets don't store plugin vendors.
//!
//! Fixes change only the ID digits inside the plugin's block; every other
//! byte of the XML stays as Live wrote it (the gzip wrapper is rewritten).
//! Phase 1: VST3 IDs only; VST2 → VST3 needs per-plugin state conversion.

use std::collections::HashSet;
use std::io::{Read, Write};

use crate::check::{self, Choice, Choices, Finding, Fix, Format, Plugin, Status};
use crate::library::{Entry, Library};
use crate::convert::How;
use crate::{upgrades, vst2to3};

pub struct Set {
    pub xml: String,
}

/// One plugin instance: where its info block is, and what it names.
struct Instance {
    plugin: Plugin,
    /// Byte range of the `<…PluginInfo …>…</…PluginInfo>` block.
    start: usize,
    end: usize,
    /// Byte range of its `<PluginDevice …>…</PluginDevice>`.
    device: Option<(usize, usize)>,
}

impl Set {
    pub fn parse(bytes: &[u8]) -> Result<Set, String> {
        let mut xml = String::new();
        flate2::read::GzDecoder::new(bytes).read_to_string(&mut xml).map_err(|_| "不是 Ableton Live Set（无法解压）".to_string())?;
        if !xml.starts_with("<?xml") || !xml.contains("<Ableton") {
            return Err("不是 Ableton Live Set".into());
        }
        Ok(Set { xml })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(self.xml.as_bytes()).expect("writing to memory");
        gz.finish().expect("writing to memory")
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// The `Value` of the first `<tag Value="…"` in `s`, with its offset.
fn value_of<'a>(s: &'a str, tag: &str) -> Option<(usize, &'a str)> {
    let open = format!("<{tag} Value=\"");
    let at = s.find(&open)? + open.len();
    let len = s[at..].find('"')?;
    Some((at, &s[at..at + len]))
}

/// The four `Fields` of the first `<Uid>` in `s` → the class ID as FL stores it.
fn uid(s: &str) -> Option<[u8; 16]> {
    let u = &s[s.find("<Uid>")?..];
    let mut fuid = [0u8; 16];
    for i in 0..4 {
        let (_, v) = value_of(u, &format!("Fields.{i}"))?;
        let word = v.parse::<i64>().ok()? as u32;
        fuid[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    Some(fuid_to_com(fuid))
}

fn fuid_to_com(mut b: [u8; 16]) -> [u8; 16] {
    b[..4].reverse();
    b[4..6].reverse();
    b[6..8].reverse();
    b
}

/// The bytes of a hex dump as Live writes it (line breaks and tabs between).
fn unhex(text: &str) -> Option<Vec<u8>> {
    let hex: Vec<u8> = text.bytes().filter(u8::is_ascii_hexdigit).collect();
    hex.chunks_exact(2).map(|p| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok()).collect()
}

/// The text between `<tag>` and `</tag>` in `s`, if any.
fn inner<'a>(s: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let a = s.find(&open)? + open.len();
    Some(&s[a..a + s[a..].find(&format!("</{tag}>"))?])
}

/// A plugin instance as saved, for `--dump`.
pub struct Saved {
    pub plugin: Plugin,
    /// The track it's on (the closest track name before it).
    pub track: String,
    /// VST2: `<Buffer>`; VST3: `<ProcessorState>`.
    pub state: Vec<u8>,
    /// VST3 `<ControllerState>`.
    pub controller: Vec<u8>,
    /// VST2: how Live saved it — `FBCh` (the plugin's chunk) or `FxBk`
    /// (program name, 28 bytes, then the values as f32 LE).
    pub kind: String,
}

/// Every plugin instance with its saved state, in order.
pub fn saved(set: &Set) -> Vec<Saved> {
    let xml = &set.xml;
    instances(xml)
        .into_iter()
        .map(|inst| {
            let block = &xml[inst.start..inst.end];
            let tag = "<EffectiveName Value=\"";
            let track = xml[..inst.start].rfind(tag).and_then(|i| xml[i + tag.len()..].split('"').next()).map(unescape).unwrap_or_default();
            let bytes = |t: &str| inner(block, t).and_then(unhex).unwrap_or_default();
            let (state, controller) = match inst.plugin.format {
                Format::Vst2 => (bytes("Buffer"), Vec::new()),
                Format::Vst3 => (bytes("ProcessorState"), bytes("ControllerState")),
                // Live doesn't load CLAP; `instances` never yields one.
                Format::Clap => (Vec::new(), Vec::new()),
            };
            let kind = value_of(block, "Type")
                .and_then(|(_, v)| v.parse::<i64>().ok())
                .map(|t| String::from_utf8_lossy(&(t as u32).to_be_bytes()).into_owned())
                .unwrap_or_default();
            Saved { plugin: inst.plugin, track, state, controller, kind }
        })
        .collect()
}

/// Every VST2 and VST3 instance in the set, in order.
fn instances(xml: &str) -> Vec<Instance> {
    let mut out = Vec::new();
    for (tag, format) in [("VstPluginInfo", Format::Vst2), ("Vst3PluginInfo", Format::Vst3)] {
        let (open, close) = (format!("<{tag} "), format!("</{tag}>"));
        let mut from = 0;
        while let Some(i) = xml[from..].find(&open) {
            let start = from + i;
            let Some(len) = xml[start..].find(&close) else { break };
            let end = start + len + close.len();
            from = end;
            let block = &xml[start..end];
            // The info's own fields sit outside its <Preset>.
            let outside = match (block.find("<Preset>"), block.find("</Preset>")) {
                (Some(a), Some(b)) => format!("{}{}", &block[..a], &block[b..]),
                _ => block.to_string(),
            };
            let plugin = match format {
                Format::Vst2 => {
                    let Some(id) = value_of(&outside, "UniqueId").and_then(|(_, v)| v.parse::<i64>().ok()) else { continue };
                    let name = value_of(&outside, "PlugName").map(|(_, v)| unescape(v)).unwrap_or_default();
                    Plugin { format, id: (id as u32).to_be_bytes().to_vec(), name, vendor: String::new() }
                }
                Format::Vst3 => {
                    let Some(id) = uid(&outside) else { continue };
                    let name = value_of(&outside, "Name").map(|(_, v)| unescape(v)).unwrap_or_default();
                    Plugin { format, id: id.to_vec(), name, vendor: String::new() }
                }
                // Live doesn't load CLAP.
                Format::Clap => continue,
            };
            let device = xml[..start].rfind("<PluginDevice ").and_then(|ds| {
                let close = "</PluginDevice>";
                let de = end + xml[end..].find(close)? + close.len();
                (!xml[ds..start].contains(close)).then_some((ds, de))
            });
            out.push(Instance { plugin, start, end, device });
        }
    }
    out.sort_by_key(|i| i.start);
    out
}

fn assess(lib: &Library, plugin: &Plugin) -> (Status, Option<Fix>) {
    let (status, fix) = found(lib, plugin);
    (upgrades::deprecated(status, plugin), fix)
}

/// Status by format and ID, and the suggested fix.
fn found(lib: &Library, plugin: &Plugin) -> (Status, Option<Fix>) {
    match plugin.format {
        Format::Vst2 => {
            let id = u32::from_be_bytes(plugin.id[..].try_into().unwrap());
            // A newer product beats the plugin's own VST3.
            let fix = match upgrades::from_vst2(id).filter(|u| u.installed_in(lib)) {
                Some(u) => Some(Fix::Migrate { to: u.to_name, verified: u.verified }),
                None => vst2to3::find(id).filter(|r| lib.is_installed(&r.class_id)).map(|r| Fix::Upgrade {
                    how: if r.verified { How::Known(r.name) } else { How::Matched(r.name) },
                    target: r.name.to_string(),
                    installed: true,
                }),
            };
            let status = match lib.vst2_installed(id) {
                Some(true) if lib.vst2_intel_only(id) => Status::Rosetta,
                installed => Status::Vst2 { installed },
            };
            (status, fix)
        }
        Format::Vst3 => {
            let (status, fix) = if lib.is_installed(&plugin.id) {
                let rosetta = lib.vst3_intel_only(&plugin.id, "", &plugin.name, "");
                (if rosetta { Status::Rosetta } else { Status::Installed }, None)
            } else {
                match target_by_name(lib, plugin) {
                    Some(k) => (Status::Mismatch, Some(Fix::Rename { target: k.name.to_string() })),
                    None => (Status::Missing, None),
                }
            };
            // A newer product that's installed here beats a rename.
            match upgrades::from_vst3(&plugin.id).filter(|u| u.installed_in(lib)) {
                Some(u) => (status, Some(Fix::Migrate { to: u.to_name, verified: u.verified })),
                None => (status, fix),
            }
        }
        // Live doesn't load CLAP; `instances` never yields one.
        Format::Clap => (Status::Missing, None),
    }
}

/// The one installed VST3 of this name (sets don't store vendors).
fn target_by_name<'a>(lib: &'a Library, plugin: &Plugin) -> Option<&'a Entry> {
    match lib.matching(&plugin.name, "")[..] {
        [k] if k.class_id[..] != plugin.id[..] => Some(k),
        _ => None,
    }
}

/// Every plugin the set uses, once per plugin with its instance count.
pub fn analyse(lib: &Library, set: &Set) -> Vec<Finding> {
    let all = instances(&set.xml);
    let mut out: Vec<Finding> = Vec::new();
    for inst in &all {
        if let Some(f) = out.iter_mut().find(|f| f.plugin == inst.plugin) {
            f.instances += 1;
            continue;
        }
        let (status, fix) = assess(lib, &inst.plugin);
        out.push(Finding { plugin: inst.plugin.clone(), status, fix, instances: 1 });
    }
    // A VST2 is only moved when every instance can be.
    let used = pointees(&set.xml);
    for f in out.iter_mut().filter(|f| f.plugin.format == Format::Vst2) {
        if all.iter().any(|i| i.plugin == f.plugin && !vst2_movable(&set.xml, i, &used)) {
            f.fix = None;
        }
    }
    out
}

/// The IDs automation and clip envelopes point at (`<PointeeId>`): a
/// parameter's `AutomationTarget` / `ModulationTarget` IDs are in here when
/// something in the set moves it.
fn pointees(xml: &str) -> HashSet<&str> {
    let tag = "<PointeeId Value=\"";
    xml.match_indices(tag).filter_map(|(i, _)| xml[i + tag.len()..].split('"').next()).collect()
}

/// The parameter slots in a device's `<ParameterList>`, as ranges of `device`.
fn slots(device: &str) -> Vec<(usize, usize)> {
    let Some(list) = device.find("<ParameterList>") else { return Vec::new() };
    let end = device[list..].find("</ParameterList>").map_or(device.len(), |e| list + e);
    let mut out = Vec::new();
    let mut at = list;
    while let Some(i) = device[at..end].find("<Plugin") {
        let open = at + i;
        let name: String = device[open + 1..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        let close = format!("</{name}>");
        let Some(len) = device[open..end].find(&close) else { break };
        out.push((open, open + len + close.len()));
        at = open + len + close.len();
    }
    out
}

/// An empty parameter slot as Live writes it: no parameter, no name, no place
/// in the list (`VisualIndex` is Live's `0x3fffffff`).
const UNBOUND: [(&str, &str); 3] = [("ParameterId", "-1"), ("ParameterName", ""), ("VisualIndex", "1073741823")];

/// Whether a slot is bound to a plugin parameter (`<ParameterId>` not -1).
fn bound(slot: &str) -> bool {
    value_of(slot, "ParameterId").is_some_and(|(_, v)| v != UNBOUND[0].1)
}

/// Whether something in the set uses a slot: an envelope points at it, or it
/// is MIDI-mapped.
fn in_use(slot: &str, used: &HashSet<&str>) -> bool {
    let target = |tag: &str| {
        let open = format!("<{tag} Id=\"");
        slot.find(&open).and_then(|i| slot[i + open.len()..].split('"').next())
    };
    slot.contains("<KeyMidi>") || [target("AutomationTarget"), target("ModulationTarget")].into_iter().flatten().any(|id| used.contains(id))
}

/// Whether a VST2 device can become a VST3 one: it has a device around it and
/// a chunk, and no bound parameter slot is automated or mapped (the VST3
/// numbers its parameters differently, so they would point at the wrong
/// controls). Live binds a small plugin's first parameters by itself; those
/// slots are unbound on the way (`unbind`).
fn vst2_movable(xml: &str, inst: &Instance, used: &HashSet<&str>) -> bool {
    let Some((ds, de)) = inst.device else { return false };
    let device = &xml[ds..de];
    xml[inst.start..inst.end].contains("<Buffer>")
        && slots(device).into_iter().all(|(a, b)| !bound(&device[a..b]) || !in_use(&device[a..b], used))
}

/// `device` with every bound parameter slot unbound, as Live writes an empty
/// one: ID -1, no name, no place in the list. Live binds the VST3's own
/// parameters when it loads the plugin.
fn unbind(device: &str) -> String {
    let mut out = device.to_string();
    for (a, b) in slots(device).into_iter().rev() {
        let slot = &device[a..b];
        if !bound(slot) {
            continue;
        }
        let mut s = slot.to_string();
        for (tag, value) in UNBOUND {
            if let Some((at, v)) = value_of(&s, tag) {
                let len = v.len();
                s.replace_range(at..at + len, value);
            }
        }
        out.replace_range(a..b, &s);
    }
    out
}

/// What an instance becomes under the choices.
struct Change {
    class_id: [u8; 16],
    reset: bool,
    /// 升级插件: the new product's name and how its state converts.
    upgrade: Option<&'static upgrades::Upgrade>,
    /// The instance is a VST2 that becomes this VST3.
    from_vst2: Option<NewVst3>,
}

/// The VST3 a VST2 device becomes: an upgrade's product, or the plugin's own
/// VST3 (`vst2to3.rs`).
#[derive(Clone, Copy)]
enum NewVst3 {
    Upgrade(&'static upgrades::Upgrade),
    Same(&'static vst2to3::Rule),
}

impl NewVst3 {
    fn class_id(self) -> [u8; 16] {
        match self {
            NewVst3::Upgrade(u) => u.to,
            NewVst3::Same(r) => r.class_id,
        }
    }
    fn name(self) -> &'static str {
        match self {
            NewVst3::Upgrade(u) => u.to_name,
            NewVst3::Same(r) => r.name,
        }
    }
    fn live(self) -> (u32, u32, u32) {
        match self {
            NewVst3::Upgrade(u) => u.live,
            NewVst3::Same(r) => r.live,
        }
    }
    fn state(self, chunk: &[u8]) -> Option<Vec<u8>> {
        match self {
            NewVst3::Upgrade(u) => (u.state)(chunk),
            NewVst3::Same(r) => r.state.convert(r.fourcc, chunk),
        }
    }
}

fn target(lib: &Library, plugin: &Plugin, choice: Option<Choice>) -> Option<Change> {
    let (_, fix) = assess(lib, plugin);
    let decision = check::decide(fix.as_ref(), choice)?;
    if plugin.format == Format::Vst2 {
        // Only a rule moves a VST2 (no picks: its state needs one).
        let id = u32::from_be_bytes(plugin.id[..].try_into().ok()?);
        let new = match fix? {
            Fix::Migrate { .. } => NewVst3::Upgrade(upgrades::from_vst2(id)?),
            _ => NewVst3::Same(vst2to3::find(id)?),
        };
        return (decision.pick.is_none()).then_some(Change { class_id: new.class_id(), reset: decision.reset, upgrade: None, from_vst2: Some(new) });
    }
    let (class_id, upgrade) = match (decision.pick, &fix) {
        (Some(id), _) => (id, None),
        (None, Some(Fix::Migrate { .. })) => {
            let u = upgrades::from_vst3(&plugin.id)?;
            (u.to, Some(u))
        }
        (None, _) => (target_by_name(lib, plugin)?.class_id, None),
    };
    Some(Change { class_id, reset: decision.reset, upgrade, from_vst2: None })
}

/// The four `<Fields.N>` words of a class ID (as FL stores it), as Live writes them.
fn uid_words(class_id: [u8; 16]) -> [i32; 4] {
    let fuid = fuid_to_com(class_id); // the swap is its own inverse
    std::array::from_fn(|i| u32::from_be_bytes(fuid[4 * i..4 * i + 4].try_into().unwrap()) as i32)
}

/// A `<VstPluginInfo>` block as `new`'s `<Vst3PluginInfo>`: window position,
/// on/off and overwrite number carried over, the chunk through `new`'s
/// conversion as `<ProcessorState>` (kept verbatim, line breaks and all, when
/// the conversion leaves it as is).
fn vst3_info_from_vst2(block: &str, new: NewVst3, reset: bool) -> Option<String> {
    let val = |tag: &str, default: &'static str| value_of(block, tag).map_or(default.to_string(), |(_, v)| v.to_string());
    let id = block.strip_prefix("<VstPluginInfo Id=\"").and_then(|r| r.split('"').next()).unwrap_or("0");
    let preset_id = block.find("<VstPreset Id=\"").and_then(|i| block[i + 15..].split('"').next()).unwrap_or("0");
    let (a, b) = (block.find("<Buffer>")? + "<Buffer>".len(), block.find("</Buffer>")?);
    let text = &block[a..b];
    let old = unhex(text)?;
    let converted = new.state(&old)?;
    let state = if reset {
        "<ProcessorState />".to_string()
    } else if converted == old {
        format!("<ProcessorState>{text}</ProcessorState>")
    } else {
        format!("<ProcessorState>{}</ProcessorState>", converted.iter().map(|b| format!("{b:02X}")).collect::<String>())
    };
    let w = uid_words(new.class_id());
    let uid = format!(
        "<Uid>\n<Fields.0 Value=\"{}\" />\n<Fields.1 Value=\"{}\" />\n<Fields.2 Value=\"{}\" />\n<Fields.3 Value=\"{}\" />\n</Uid>",
        w[0], w[1], w[2], w[3]
    );
    let (inputs, outputs, device_type) = new.live();
    Some(format!(
        r#"<Vst3PluginInfo Id="{id}">
<WinPosX Value="{x}" />
<WinPosY Value="{y}" />
<NumAudioInputs Value="{inputs}" />
<NumAudioOutputs Value="{outputs}" />
<IsPlaceholderDevice Value="false" />
<Preset>
<Vst3Preset Id="{preset_id}">
<OverwriteProtectionNumber Value="{opn}" />
<MpeEnabled Value="0" />
<MpeSettings>
<ZoneType Value="0" />
<FirstNoteChannel Value="1" />
<LastNoteChannel Value="15" />
</MpeSettings>
<ParameterSettings />
<IsOn Value="{on}" />
<PowerMacroControlIndex Value="-1" />
<PowerMacroMappingRange>
<Min Value="64" />
<Max Value="127" />
</PowerMacroMappingRange>
<IsFolded Value="false" />
<StoredAllParameters Value="true" />
<DeviceLomId Value="0" />
<DeviceViewLomId Value="0" />
<IsOnLomId Value="0" />
<ParametersListWrapperLomId Value="0" />
{uid}
<DeviceType Value="{device_type}" />
{state}
<ControllerState />
<Name Value="" />
<PresetRef />
</Vst3Preset>
</Preset>
<Name Value="{name}" />
{uid}
<DeviceType Value="{device_type}" />
</Vst3PluginInfo>"#,
        x = val("WinPosX", "0"),
        y = val("WinPosY", "0"),
        opn = val("OverwriteProtectionNumber", "3074"),
        on = val("IsOn", "true"),
        name = escape(new.name()),
    ))
}

/// A device's `<BranchDeviceId>` (the browser's link to the plugin) pointed
/// at the new VST3: `device:vst:<kind>:…` → `device:vst3:<kind>:<FUID>`.
fn with_branch_id(device: &str, class_id: [u8; 16]) -> String {
    let tag = "<BranchDeviceId Value=\"device:vst:";
    let Some(i) = device.find(tag) else { return device.to_string() };
    let at = i + tag.len();
    let Some(len) = device[at..].find('"') else { return device.to_string() };
    let kind = device[at..at + len].split(':').next().unwrap_or("instr");
    let f = fuid_to_com(class_id);
    let hex: String = f.iter().map(|b| format!("{b:02x}")).collect();
    let fuid = format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]);
    let mut out = device.to_string();
    out.replace_range(i..at + len, &format!("<BranchDeviceId Value=\"device:vst3:{kind}:{fuid}"));
    out
}

/// `block` (a VST3 info) under another product: its info `<Name>` and its
/// `<ProcessorState>` (hex) through the upgrade's conversion.
fn upgraded(block: &str, up: &upgrades::Upgrade) -> Option<String> {
    let mut out = block.to_string();
    let (open, close) = ("<ProcessorState>", "</ProcessorState>");
    if let (Some(a), Some(b)) = (out.find(open), out.find(close)) {
        let hex: String = out[a + open.len()..b].chars().filter(|c| c.is_ascii_hexdigit()).collect();
        let new = (up.state)(&unhex(&hex)?)?;
        if new.len() * 2 != hex.len() || new.iter().zip(hex.as_bytes().chunks(2)).any(|(n, h)| format!("{n:02X}").as_bytes() != h) {
            let text: String = new.iter().map(|b| format!("{b:02X}")).collect();
            out.replace_range(a + open.len()..b, &text);
        }
    }
    // The info's own name sits after its <Preset>.
    let after = out.find("</Preset>").map_or(0, |i| i + "</Preset>".len());
    let tag = "<Name Value=\"";
    if let Some(i) = out[after..].find(tag) {
        let at = after + i + tag.len();
        if let Some(len) = out[at..].find('"') {
            out.replace_range(at..at + len, up.to_name);
        }
    }
    Some(out)
}

/// `block` with its saved VST3 state emptied: Live then opens the plugin with
/// its defaults.
fn without_state(block: &str) -> String {
    let mut out = block.to_string();
    for tag in ["ProcessorState", "ControllerState"] {
        let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
        if let (Some(a), Some(b)) = (out.find(&open), out.find(&close)) {
            out.replace_range(a..b + close.len(), &format!("<{tag} />"));
        }
    }
    out
}

/// `block` with every `<Fields.N Value="…"` (both `<Uid>`s) set to `class_id`.
fn with_uid(block: &str, class_id: [u8; 16]) -> String {
    let fuid = fuid_to_com(class_id); // the swap is its own inverse
    let mut out = block.to_string();
    for i in 0..4 {
        let word = u32::from_be_bytes(fuid[4 * i..4 * i + 4].try_into().unwrap()) as i32;
        let open = format!("<Fields.{i} Value=\"");
        let mut from = 0;
        while let Some(at) = out[from..].find(&open) {
            let at = from + at + open.len();
            let Some(len) = out[at..].find('"') else { break };
            out.replace_range(at..at + len, &word.to_string());
            from = at;
        }
    }
    out
}

/// Applies the choices (and the default fixes); returns how many instances changed.
pub fn apply(lib: &Library, set: &mut Set, choices: &Choices) -> usize {
    let mut changed = 0;
    // Back to front, so earlier offsets stay valid.
    for inst in instances(&set.xml).into_iter().rev() {
        if let Some(change) = target(lib, &inst.plugin, choices.get(&inst.plugin).copied()) {
            if let Some(new) = change.from_vst2 {
                let Some((ds, de)) = inst.device else { continue };
                if !vst2_movable(&set.xml, &inst, &pointees(&set.xml)) {
                    continue;
                }
                let Some(info) = vst3_info_from_vst2(&set.xml[inst.start..inst.end], new, change.reset) else { continue };
                let device = format!("{}{}{}", &set.xml[ds..inst.start], info, unbind(&set.xml[inst.end..de]));
                set.xml.replace_range(ds..de, &with_branch_id(&device, new.class_id()));
                changed += 1;
                continue;
            }
            let block = with_uid(&set.xml[inst.start..inst.end], change.class_id);
            let block = match change.upgrade {
                Some(up) => match upgraded(&block, up) {
                    Some(b) => b,
                    None => continue,
                },
                None => block,
            };
            let block = if change.reset { without_state(&block) } else { block };
            set.xml.replace_range(inst.start..inst.end, &block);
            changed += 1;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{Host, get as library};

    const SET: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Ableton MajorVersion="5" Creator="Ableton Live 12.2.1">
	<PluginDevice Id="1"><PluginDesc>
		<Vst3PluginInfo Id="0">
			<Preset><Vst3Preset Id="3">
				<Uid><Fields.0 Value="1448301654" /><Fields.1 Value="1769234806" /><Fields.2 Value="1769234796" /><Fields.3 Value="0" /></Uid>
				<ProcessorState>0A0B</ProcessorState><Name Value="" />
			</Vst3Preset></Preset>
			<Name Value="Vital" />
			<Uid><Fields.0 Value="1448301654" /><Fields.1 Value="1769234806" /><Fields.2 Value="1769234796" /><Fields.3 Value="0" /></Uid>
		</Vst3PluginInfo>
	</PluginDesc></PluginDevice>
	<PluginDevice Id="2"><PluginDesc>
		<VstPluginInfo Id="0">
			<Path Value="/Library/Audio/Plug-Ins/VST/ValhallaShimmer_x64.vst" />
			<PlugName Value="Valhalla &amp; Shimmer" />
			<UniqueId Value="1936223602" />
			<Preset><VstPreset Id="2"><UniqueId Value="1" /><Buffer>00</Buffer></VstPreset></Preset>
		</VstPluginInfo>
	</PluginDesc></PluginDevice>
	<PluginDevice Id="3"><PluginDesc>
		<Vst3PluginInfo Id="0">
			<Name Value="JUCE thing" />
			<Uid><Fields.0 Value="-1412567295" /><Fields.1 Value="-1852769557" /><Fields.2 Value="1" /><Fields.3 Value="2" /></Uid>
		</Vst3PluginInfo>
	</PluginDesc></PluginDevice>
</Ableton>
"#;

    fn set() -> Set {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(SET.as_bytes()).unwrap();
        Set::parse(&gz.finish().unwrap()).unwrap()
    }

    #[test]
    fn finds_vst2_and_vst3_instances() {
        let found = instances(&set().xml);
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].plugin.format, Format::Vst3);
        assert_eq!(found[0].plugin.name, "Vital");
        assert_eq!(found[0].plugin.id, b"VTSVtivaital\0\0\0\0");
        assert_eq!(found[1].plugin.format, Format::Vst2);
        assert_eq!(found[1].plugin.name, "Valhalla & Shimmer");
        assert_eq!(found[1].plugin.id, 1936223602u32.to_be_bytes());
        // ABCDEF01 stored as a negative word.
        assert_eq!(found[2].plugin.id[..4], [0x01, 0xef, 0xcd, 0xab]);
    }

    #[test]
    fn picking_changes_only_the_id_digits() {
        let mut s = set();
        let jucey = instances(&s.xml)[2].plugin.clone();
        let mut choices = Choices::new();
        choices.insert(jucey.clone(), Choice::Pick { id: *b"XTSVsfsXerum\0\0\0\0", reset: false });
        // ValhallaShimmer's VST2 would upgrade by default; keep it as it is here.
        choices.insert(instances(&s.xml)[1].plugin.clone(), Choice::Off);
        assert_eq!(apply(library(Host::Live), &mut s, &choices), 1);
        let after = instances(&s.xml);
        assert_eq!(after[2].plugin.id, b"XTSVsfsXerum\0\0\0\0");
        assert_eq!(after[2].plugin.name, "JUCE thing");
        // Everything else is untouched.
        assert_eq!(&s.xml[..after[2].start], &SET[..after[2].start]);
        assert!(s.xml.contains(r#"<Fields.0 Value="1448301654" />"#));
        assert!(!s.xml.contains("-1412567295"));
        // Round trip through gzip.
        assert_eq!(Set::parse(&s.to_bytes()).unwrap().xml, s.xml);
    }

    #[test]
    fn vst3_uid_in_preset_changes_too() {
        let mut s = set();
        let vital = instances(&s.xml)[0].plugin.clone();
        let mut choices = Choices::new();
        choices.insert(vital, Choice::Pick { id: [7; 16], reset: true });
        apply(library(Host::Live), &mut s, &choices);
        assert_eq!(s.xml.matches("1448301654").count(), 0);
        assert_eq!(instances(&s.xml)[0].plugin.id, [7; 16]);
        // Reset: the state is gone, the rest of the block stays.
        assert!(s.xml.contains("<ProcessorState />") && !s.xml.contains("0A0B"));
        assert!(s.xml.contains("<Name Value=\"Vital\" />"));
    }

    #[test]
    fn upgrade_renames_and_keeps_state() {
        let up = upgrades::from_vst3(b"NTSV$ikDontakt\0\0").unwrap();
        let block = r#"<Vst3PluginInfo Id="0"><Preset><Vst3Preset Id="3"><ProcessorState>0A0B</ProcessorState><Name Value="" /></Vst3Preset></Preset><Name Value="Kontakt" /></Vst3PluginInfo>"#;
        let out = upgraded(block, up).unwrap();
        assert!(out.contains(r#"</Preset><Name Value="Kontakt 8" />"#));
        assert!(out.contains("<ProcessorState>0A0B</ProcessorState>"));
        assert!(out.contains(r#"<Vst3Preset Id="3"><ProcessorState>0A0B</ProcessorState><Name Value="" />"#));
    }

    const KONTAKT_VST2: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Ableton MajorVersion="5">
<PluginDevice Id="7"><On /><SourceContext><Value><BranchSourceContext Id="0">
<BranchDeviceId Value="device:vst:instr:1315513412?n=Kontakt" />
</BranchSourceContext></Value></SourceContext>
<PluginDesc>
<VstPluginInfo Id="0">
<WinPosX Value="12" />
<WinPosY Value="34" />
<Path Value="E:/Plugin 64/Kontakt.dll" />
<PlugName Value="Kontakt" />
<UniqueId Value="1315513412" />
<Preset>
<VstPreset Id="5">
<OverwriteProtectionNumber Value="2816" />
<IsOn Value="false" />
<Buffer>
98720E0000000000
6873696E
</Buffer>
<UniqueId Value="1315513412" />
</VstPreset>
</Preset>
</VstPluginInfo>
</PluginDesc>
<ParameterList><PluginFloatParameter Id="0"><ParameterId Value="-1" /></PluginFloatParameter></ParameterList>
</PluginDevice>
</Ableton>
"#;

    #[test]
    fn kontakt_vst2_device_becomes_kontakt_8() {
        let up = upgrades::from_vst2(u32::from_be_bytes(*b"Ni$D")).unwrap();
        let found = instances(KONTAKT_VST2);
        assert_eq!(found.len(), 1);
        assert!(vst2_movable(KONTAKT_VST2, &found[0], &pointees(KONTAKT_VST2)));
        let inst = &found[0];
        let info = vst3_info_from_vst2(&KONTAKT_VST2[inst.start..inst.end], NewVst3::Upgrade(up), false).unwrap();
        let (ds, de) = inst.device.unwrap();
        let device = format!("{}{}{}", &KONTAKT_VST2[ds..inst.start], info, &KONTAKT_VST2[inst.end..de]);
        let device = with_branch_id(&device, up.to);
        let xml = format!("{}{}{}", &KONTAKT_VST2[..ds], device, &KONTAKT_VST2[de..]);
        // It reads back as Kontakt 8's VST3 with the chunk verbatim.
        let after = instances(&xml);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].plugin.format, Format::Vst3);
        assert_eq!(after[0].plugin.id, up.to);
        assert_eq!(after[0].plugin.name, "Kontakt 8");
        assert!(xml.contains("<ProcessorState>\n98720E0000000000\n6873696E\n</ProcessorState>"));
        assert!(xml.contains(r#"<WinPosX Value="12" />"#) && xml.contains(r#"<IsOn Value="false" />"#));
        assert!(xml.contains(r#"<Vst3Preset Id="5">"#) && xml.contains(r#"<OverwriteProtectionNumber Value="2816" />"#));
        assert!(xml.contains("device:vst3:instr:5653544e-694b-386b-6f6e-74616b742038"));
        assert!(!xml.contains("VstPluginInfo") && !xml.contains("<Buffer>"));
        // A bound slot that nothing uses is unbound on the way…
        let bound = KONTAKT_VST2.replace(
            r#"<ParameterId Value="-1" />"#,
            r#"<ParameterName Value="Volume" /><ParameterId Value="3" /><VisualIndex Value="0" /><AutomationTarget Id="9"></AutomationTarget>"#,
        );
        let inst = &instances(&bound)[0];
        assert!(vst2_movable(&bound, inst, &pointees(&bound)));
        let (_, de) = inst.device.unwrap();
        let rest = unbind(&bound[inst.end..de]);
        assert!(rest.contains(r#"<ParameterName Value="" /><ParameterId Value="-1" /><VisualIndex Value="1073741823" />"#));
        // …but an automated or MIDI-mapped one stops it.
        let automated = bound.replace("</Ableton>", r#"<EnvelopeTarget><PointeeId Value="9" /></EnvelopeTarget></Ableton>"#);
        assert!(!vst2_movable(&automated, &instances(&automated)[0], &pointees(&automated)));
        let mapped = bound.replace("<AutomationTarget", "<KeyMidi></KeyMidi><AutomationTarget");
        assert!(!vst2_movable(&mapped, &instances(&mapped)[0], &pointees(&mapped)));
    }

    #[test]
    fn rejects_other_files() {
        assert!(Set::parse(b"FLhd").is_err());
    }
}
