//! FL Studio projects (`.flp`) for 检查工程: every plugin instance's status
//! against FL's plugin library, the suggested fix, and applying the choices.
//! Instances are converted by `convert.rs` (VST2 / CLAP → VST3) and
//! `repair.rs` (VST3 IDs).

use crate::check::{self, Choice, Choices, Finding, Fix, Format, Plugin, Status};
use crate::convert::{self, CLASS_ID, CLAP_ID, How, NAME, PATH, PLUGIN_DATA, STATE, VENDOR, get, plugin_records, text, wrapper_version};
use crate::flp::{Project, Records, write_records};
use crate::library::{Entry, Library};
use crate::{plugins, repair, upgrades, vst3};

/// The plugin an instance names.
fn plugin_of(records: &[(u32, Vec<u8>)]) -> Option<Plugin> {
    let (format, id) = match convert::fourcc(records) {
        Some(f) => (Format::Vst2, f.to_be_bytes().to_vec()),
        None => match (get(records, CLASS_ID), get(records, CLAP_ID)) {
            (Some(id), _) => (Format::Vst3, id.to_vec()),
            (None, Some(id)) => (Format::Clap, id.to_vec()),
            (None, None) => return None,
        },
    };
    Some(Plugin { format, id, name: text(records, NAME), vendor: text(records, VENDOR) })
}

fn name_of(lib: &Library, class_id: &[u8]) -> Option<String> {
    lib.by_class_id(class_id)
        .map(|k| k.name.to_string())
        .or_else(|| plugins::RULES.iter().find(|r| r.class_id[..] == *class_id).map(|r| r.name.to_string()))
}

/// Status and suggested fix for one instance.
fn assess(lib: &Library, old: &[(u32, Vec<u8>)], plugin: &Plugin, in_project: &[Records]) -> (Status, Option<Fix>) {
    let (status, fix) = found(lib, old, plugin, in_project);
    (upgrades::deprecated(status, plugin), fix)
}

/// Status by format and ID, and the suggested fix.
fn found(lib: &Library, old: &[(u32, Vec<u8>)], plugin: &Plugin, in_project: &[Records]) -> (Status, Option<Fix>) {
    match plugin.format {
        Format::Vst2 => {
            let fourcc = u32::from_be_bytes(plugin.id[..].try_into().unwrap());
            let chunked = matches!(get(old, STATE).and_then(convert::vst2_state), Some(convert::Vst2State::Chunk(_)));
            // A newer product that's installed here beats this plugin's own VST3.
            let fix = match upgrades::from_vst2(fourcc).filter(|u| chunked && u.builtin_target().is_some() && u.installed_in(lib)) {
                Some(u) => Some(Fix::Migrate { to: u.to_name, verified: u.verified }),
                None => convert::upgrade_instance(lib, old, in_project, None).ok().map(|up| Fix::Upgrade {
                    target: name_of(lib, &up.class_id).unwrap_or_else(|| plugin.name.clone()),
                    installed: lib.is_installed(&up.class_id),
                    how: up.how,
                }),
            };
            let status = match lib.vst2_installed(fourcc) {
                Some(true) if lib.vst2_intel_only(fourcc) => Status::Rosetta,
                installed => Status::Vst2 { installed },
            };
            (status, fix)
        }
        Format::Vst3 => {
            let (status, fix) = match repair::repair_instance(lib, old, in_project).1 {
                How::Recognized if lib.vst3_intel_only(&plugin.id, &text(old, PATH), &plugin.name, &plugin.vendor) => {
                    (Status::Rosetta, None)
                }
                How::Recognized => (Status::Installed, None),
                How::Relinked(rule) => (Status::Mismatch, Some(Fix::Relink { rule })),
                How::Reidentified => {
                    let target = lib.matching(&plugin.name, &plugin.vendor).first().map(|k| k.name.to_string());
                    (Status::Mismatch, Some(Fix::Rename { target: target.unwrap_or_default() }))
                }
                _ => (Status::Missing, None),
            };
            // A newer product that's installed here beats a rename.
            match upgrades::from_vst3(&plugin.id).filter(|u| u.builtin_target().is_some() && u.installed_in(lib)) {
                Some(u) => (status, Some(Fix::Migrate { to: u.to_name, verified: u.verified })),
                None => (status, fix),
            }
        }
        Format::Clap => {
            let target = convert::clap_target(lib, plugin, in_project, old);
            let installed = target.as_ref().is_some_and(|t| lib.is_installed(&t.class_id));
            // Only hand the state over when both sides are FabFilter's FFBS
            // layout; another CLAP plugin would open with the wrong settings.
            let convertible = target
                .as_ref()
                .is_some_and(|t| get(old, STATE).and_then(|s| convert::fabfilter_clap_state(s, Some(t))).is_some());
            let fix = target.as_ref().filter(|_| convertible).map(|t| Fix::Upgrade {
                how: How::Known("FabFilter CLAP"),
                target: name_of(lib, &t.class_id).unwrap_or_else(|| plugin.name.clone()),
                installed,
            });
            (Status::Clap { installed: Some(installed) }, fix)
        }
    }
}

/// Every plugin the project uses, once per plugin with its instance count.
pub fn analyse(lib: &Library, project: &Project) -> Vec<Finding> {
    let in_project = convert::vst3_instances(project);
    let mut out: Vec<Finding> = Vec::new();
    for event in project.events.iter().filter(|e| e.id == PLUGIN_DATA) {
        let Some(old) = plugin_records(&event.data) else { continue };
        let Some(plugin) = plugin_of(&old) else { continue };
        if let Some(f) = out.iter_mut().find(|f| f.plugin == plugin) {
            f.instances += 1;
            continue;
        }
        let (status, fix) = assess(lib, &old, &plugin, &in_project);
        out.push(Finding { plugin, status, fix, instances: 1 });
    }
    out
}

/// The new records for one instance under the user's choices, if it changes.
fn change(lib: &Library, old: &[(u32, Vec<u8>)], plugin: &Plugin, choice: Option<Choice>, in_project: &[Records]) -> Option<Records> {
    let (_, fix) = assess(lib, old, plugin, in_project);
    let decision = check::decide(fix.as_ref(), choice)?;
    let records = match (decision.pick, plugin.format) {
        (None, Format::Vst3) if matches!(fix, Some(Fix::Migrate { .. })) => {
            let up = upgrades::from_vst3(&plugin.id)?;
            let target = repair::target_in(in_project, &up.to).or_else(|| up.builtin_target())?;
            repair::move_vst3(old, &target, up.state, Some(up.to_name))?
        }
        (None, Format::Vst2) if matches!(fix, Some(Fix::Migrate { .. })) => {
            let up = upgrades::from_vst2(u32::from_be_bytes(plugin.id[..].try_into().ok()?))?;
            let target = repair::target_in(in_project, &up.to).or_else(|| up.builtin_target())?;
            convert::vst2_to_product(old, &target, up.state, up.to_name)?
        }
        (Some(class_id), Format::Vst2) => {
            let target: &Entry = lib.by_class_id(&class_id)?;
            convert::upgrade_instance(lib, old, in_project, Some(target)).ok()?.records
        }
        (Some(class_id), Format::Vst3) => repair::retarget(old, &class_id),
        (Some(class_id), Format::Clap) => {
            // Picking the same plugin keeps FabFilter's settings; picking any
            // other plugin re-identifies the instance and drops its state.
            let same = convert::clap_target(lib, plugin, in_project, old).filter(|t| t.class_id == class_id);
            match same {
                Some(target) => {
                    let name = vst3_template_name(in_project, &target.class_id);
                    convert::clap_to_vst3(old, &target, name.as_deref())?
                }
                None => {
                    let entry: &Entry = lib.by_class_id(&class_id)?;
                    convert::clap_retarget(old, &picked_target(entry, old), Some(entry.name), entry.instrument)
                }
            }
        }
        (None, Format::Vst2) => convert::upgrade_instance(lib, old, in_project, None).ok()?.records,
        (None, Format::Vst3) => repair::repair_instance(lib, old, in_project).0?,
        (None, Format::Clap) => {
            let target = convert::clap_target(lib, plugin, in_project, old)?;
            let name = vst3_template_name(in_project, &target.class_id);
            convert::clap_to_vst3(old, &target, name.as_deref())?
        }
    };
    // Without its state record FL loads the plugin with its defaults (FL's own
    // plugin presets, `.fst`, carry none either).
    Some(if decision.reset { records.into_iter().filter(|(id, _)| *id != STATE).collect() } else { records })
}

/// FL's own VST3 instance of this class ID names the plugin the way FL shows
/// it (`FabFilter Pro-Q 4` rather than the library's `Pro-Q 4`).
fn vst3_template_name(in_project: &[Records], class_id: &[u8]) -> Option<String> {
    in_project
        .iter()
        .find(|r| get(r, CLASS_ID) == Some(class_id))
        .map(|r| text(r, NAME))
        .filter(|n| !n.is_empty())
}

/// An installed VST3 from the library, as a target for a CLAP instance that
/// has to lose its state.
fn picked_target(entry: &Entry, old: &[(u32, Vec<u8>)]) -> convert::Target {
    let path = entry.path.map(str::to_string).unwrap_or_else(|| {
        let bundle = entry.vst3_file.trim_end_matches(".vst3");
        vst3::default_path(bundle, &text(old, PATH))
    });
    convert::Target { class_id: entry.class_id.to_vec(), path, state: None }
}

/// Applies the choices (and the default fixes); returns how many instances changed.
pub fn apply(lib: &Library, project: &mut Project, choices: &Choices) -> usize {
    let in_project = convert::vst3_instances(project);
    let mut changed = 0;
    for event in project.events.iter_mut().filter(|e| e.id == PLUGIN_DATA) {
        let Some(old) = plugin_records(&event.data) else { continue };
        let Some(plugin) = plugin_of(&old) else { continue };
        if let Some(records) = change(lib, &old, &plugin, choices.get(&plugin).copied(), &in_project) {
            let version = wrapper_version(&event.data).unwrap_or(10);
            event.data = write_records(version, &records);
            changed += 1;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::pending;
    use crate::convert::tests::project;
    use crate::flp::read_records;
    use crate::library::{Host, get as library};
    use crate::convert::{CLAP_ID, FLAGS, FOURCC, STATE, VST3_COMPONENT, VST3_HEADER, VST3_PARAM_IDS};

    const PROQ4_ID: [u8; 16] =
        [0x72, 0xbd, 0x57, 0xed, 0x60, 0x5c, 0x7e, 0x46, 0xa6, 0x4d, 0xd2, 0xf4, 0x00, 0x75, 0x8b, 0x6f];

    fn vst3(class_id: &[u8], name: &str, vendor: &str) -> Vec<u8> {
        let state = write_records(1, &[(VST3_COMPONENT, b"keep".to_vec())]);
        write_records(
            12,
            &[
                (FLAGS, 7u32.to_le_bytes().to_vec()),
                (CLASS_ID, class_id.to_vec()),
                (NAME, name.as_bytes().to_vec()),
                (VENDOR, vendor.as_bytes().to_vec()),
                (STATE, state),
            ],
        )
    }

    fn serum_vst2() -> Vec<u8> {
        let mut state = vec![0xf7, 0xff, 0xff, 0xff, 0x0d, 0xfe, 0xff, 0xff, 0xff];
        state.extend(5u64.to_le_bytes());
        state.extend([0; 4]);
        state.extend(b"patch");
        write_records(
            10,
            &[(FLAGS, vec![0; 16]), (FOURCC, b"XsfX".to_vec()), (NAME, b"Serum".to_vec()), (VENDOR, b"Xfer Records".to_vec()), (STATE, state)],
        )
    }

    fn sample() -> Project {
        Project::parse(&project(vec![
            (PLUGIN_DATA, serum_vst2()),
            (PLUGIN_DATA, serum_vst2()),
            (PLUGIN_DATA, vst3(b"XTSVsfsXerum\0\0\0\0", "Serum", "Xfer Records")),
            (PLUGIN_DATA, vst3(&[7; 16], "FabFilter Pro-Q 3", "FabFilter")),
            (PLUGIN_DATA, vst3(&[9; 16], "RealLPC", "Nowhere")),
        ]))
        .unwrap()
    }

    #[test]
    fn findings_name_status_and_fix() {
        let f = analyse(library(Host::Fl), &sample());
        assert_eq!(f.len(), 4);
        assert_eq!(f[0].instances, 2);
        assert_eq!(f[0].status, Status::Vst2 { installed: None });
        assert!(matches!(&f[0].fix, Some(Fix::Upgrade { how: How::Known("Serum"), installed: true, .. })));
        assert_eq!(f[1].status, Status::Installed);
        assert_eq!(f[2].status, Status::Mismatch);
        assert_eq!(f[2].fix, Some(Fix::Rename { target: "FabFilter Pro-Q 3".into() }));
        assert_eq!(f[3].status, Status::Missing);
        assert_eq!(f[3].fix, None);
        // Only the official Serum upgrade is on by default; the rename is unverified.
        assert_eq!(pending(&f, &Choices::new()), 2);
    }

    #[test]
    fn choices_turn_fixes_off_and_pick_targets() {
        let f = analyse(library(Host::Fl), &sample());
        let mut choices = Choices::new();
        choices.insert(f[2].plugin.clone(), Choice::Off);
        let pick = *b"XTSVsfsXerum\0\0\0\0";
        choices.insert(f[3].plugin.clone(), Choice::Pick { id: pick, reset: true });
        assert_eq!(pending(&f, &choices), 3);

        let mut p = sample();
        assert_eq!(apply(library(Host::Fl), &mut p, &choices), 3);
        let ids: Vec<Vec<u8>> =
            p.events.iter().map(|e| get(&plugin_records(&e.data).unwrap(), CLASS_ID).unwrap().to_vec()).collect();
        assert_eq!(ids[0], pick); // Serum VST2 → VST3
        assert_eq!(ids[3], [7; 16]); // unticked
        assert_eq!(ids[4], pick); // picked
        // …with its state dropped (reset), so FL opens it with defaults.
        assert_eq!(get(&plugin_records(&p.events[4].data).unwrap(), STATE), None);
        assert!(get(&plugin_records(&p.events[0].data).unwrap(), STATE).is_some());
        let after = analyse(library(Host::Fl), &p);
        assert!(after.iter().all(|f| f.plugin.format == Format::Vst3));
    }

    fn clap_proq4() -> Vec<u8> {
        let mut state = vec![0, 0, 0, 0];
        state.extend(b"FFBS");
        state.extend(1u32.to_le_bytes());
        state.extend(2u32.to_le_bytes());
        state.extend(1.0f32.to_le_bytes());
        state.extend(0.5f32.to_le_bytes());
        state.extend(b"FQ4p\x03\0\0\0");
        write_records(
            12,
            &[
                (FLAGS, 11u32.to_le_bytes().to_vec()),
                (CLAP_ID, b"com.FabFilter.Pro-Q.4".to_vec()),
                (NAME, b"Pro-Q 4".to_vec()),
                (PATH, b"C:\\CLAP\\FabFilter Pro-Q 4.clap".to_vec()),
                (VENDOR, b"FabFilter".to_vec()),
                (STATE, state),
            ],
        )
    }

    fn proq4_vst3_template() -> Vec<u8> {
        let mut params = 139u32.to_le_bytes().to_vec();
        for i in 0..139u32 {
            params.extend(i.to_le_bytes());
        }
        let state = write_records(
            1,
            &[
                (VST3_HEADER, vec![1; 64]),
                (VST3_COMPONENT, b"old".to_vec()),
                (VST3_PARAM_IDS, params),
            ],
        );
        write_records(
            12,
            &[
                (FLAGS, 7u32.to_le_bytes().to_vec()),
                (CLASS_ID, PROQ4_ID.to_vec()),
                (NAME, b"FabFilter Pro-Q 4".to_vec()),
                (PATH, b"/Library/Audio/Plug-Ins/VST3/FabFilter Pro-Q 4.vst3".to_vec()),
                (VENDOR, b"FabFilter".to_vec()),
                (STATE, state),
            ],
        )
    }

    #[test]
    fn clap_fabfilter_moves_to_vst3_and_keeps_its_state() {
        let bytes = project(vec![
            (PLUGIN_DATA, clap_proq4()),
            (PLUGIN_DATA, proq4_vst3_template()),
        ]);
        let mut p = Project::parse(&bytes).unwrap();
        let findings = analyse(library(Host::Fl), &p);
        let clap = findings.iter().find(|f| f.plugin.format == Format::Clap).unwrap();
        assert_eq!(clap.instances, 1);
        assert_eq!(clap.plugin.id, b"com.FabFilter.Pro-Q.4");
        assert_eq!(clap.status, Status::Clap { installed: Some(true) });
        assert!(matches!(clap.fix, Some(Fix::Upgrade { how: How::Known("FabFilter CLAP"), installed: true, .. })));
        // Verified on FL 26.1.6: on by default when the VST3 is installed.
        assert_eq!(pending(&findings, &Choices::new()), 1);

        assert_eq!(apply(library(Host::Fl), &mut p, &Choices::new()), 1);
        let r = plugin_records(&p.events[0].data).unwrap();
        assert_eq!(get(&r, CLAP_ID), None);
        assert_eq!(get(&r, CLASS_ID), Some(&PROQ4_ID[..]));
        assert_eq!(get(&r, NAME), Some(&b"FabFilter Pro-Q 4"[..]));
        assert_eq!(u32::from_le_bytes(get(&r, FLAGS).unwrap()[..4].try_into().unwrap()), 7);
        let st = read_records(&get(&r, STATE).unwrap()[4..]).unwrap();
        assert_eq!(st.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [1, 3, 2, 4]);
        assert!(get(&st, VST3_COMPONENT).unwrap().starts_with(b"FFBS"));
        assert_eq!(u32::from_le_bytes(get(&st, VST3_PARAM_IDS).unwrap()[..4].try_into().unwrap()), 139);
    }

    #[test]
    fn clap_without_a_fabfilter_state_gets_no_fix() {
        let mut clap = clap_proq4();
        // Replace the state with a non-FFBS blob.
        let mut records = read_records(&clap[4..]).unwrap();
        for (id, d) in &mut records {
            if *id == STATE {
                *d = b"not a fabfilter state".to_vec();
            }
        }
        clap = write_records(12, &records);
        let p = Project::parse(&project(vec![(PLUGIN_DATA, clap)])).unwrap();
        let f = analyse(library(Host::Fl), &p);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].status, Status::Clap { installed: Some(true) });
        assert_eq!(f[0].fix, None);
        assert_eq!(pending(&f, &Choices::new()), 0);
    }
}
