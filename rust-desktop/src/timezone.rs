use crate::config::{write_json, Config};
use crate::machine::{self, Timezone};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

const JOURNAL: &str = "timezone-restore.json";

#[derive(Deserialize, Serialize)]
struct Change {
    original: Timezone,
    applied: Option<Timezone>,
    planned: Option<String>,
}

impl Change {
    fn owns(&self, current: &Timezone) -> bool {
        self.applied.as_ref() == Some(current)
            || self.planned.as_deref() == Some(current.id.as_str())
    }

    fn next(previous: Option<Self>, current: Timezone, target: &str) -> Self {
        let mut change = previous
            .filter(|previous| previous.owns(&current))
            .unwrap_or(Self {
                original: current,
                applied: None,
                planned: None,
            });
        change.planned = Some(target.to_owned());
        change
    }
}

fn load(folder: &Path) -> Result<Option<Change>, String> {
    match fs::read(folder.join(JOURNAL)) {
        Ok(json) => serde_json::from_slice(&json)
            .map(Some)
            .map_err(|_| "时区恢复记录无法解析".into()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err("时区恢复记录无法读取".into()),
    }
}

fn save(folder: &Path, change: &Change) -> Result<(), String> {
    write_json(folder, JOURNAL, change).map_err(|_| "无法保存时区恢复记录".into())
}

pub fn pending(folder: &Path) -> bool {
    folder.join(JOURNAL).is_file()
}

pub(crate) fn apply(
    folder: &Path,
    config: &Config,
    expected: &Timezone,
    target: &str,
) -> Result<bool, String> {
    machine::require_claude_stopped(config)?;
    apply_with(
        folder,
        expected,
        target,
        machine::current_timezone,
        |zone| machine::set_timezone(config, zone),
    )
}

fn apply_with(
    folder: &Path,
    expected: &Timezone,
    target: &str,
    read: impl Fn() -> Option<Timezone>,
    set: impl Fn(&str) -> bool,
) -> Result<bool, String> {
    let current = read().ok_or("无法读取原时区及夏令时设置")?;
    if &current != expected {
        return Err("检查期间 Windows 时区已变化，请重新检查".into());
    }
    if current.id == target {
        return Ok(false);
    }
    let mut change = Change::next(load(folder)?, current, target);
    save(folder, &change)?;
    if read().as_ref() != Some(expected) || !set(target) {
        return Err("时区更改未执行或未成功".into());
    }
    let applied = read()
        .filter(|zone| zone.id == target)
        .ok_or("无法确认时区更改结果")?;
    change.applied = Some(applied);
    change.planned = None;
    save(folder, &change)?;
    Ok(true)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Recovery {
    None,
    Restored,
    Preserved,
}

pub fn reconcile(folder: &Path, restore: bool) -> Result<Recovery, String> {
    if !pending(folder) {
        return Ok(Recovery::None);
    }
    let config = Config::load(folder)?;
    machine::require_claude_stopped(&config)?;
    reconcile_with(folder, restore, machine::current_timezone, |zone| {
        machine::set_timezone(&config, zone)
    })
}

fn reconcile_with(
    folder: &Path,
    restore: bool,
    read: impl Fn() -> Option<Timezone>,
    set: impl Fn(&str) -> bool,
) -> Result<Recovery, String> {
    let Some(change) = load(folder)? else {
        return Ok(Recovery::None);
    };
    if !restore {
        clear(folder)?;
        return Ok(Recovery::Preserved);
    }
    let current = read().ok_or("无法读取当前时区以执行恢复")?;
    let outcome = if current == change.original {
        Recovery::Restored
    } else if change.owns(&current) {
        let argument = if change.original.daylight_disabled {
            format!("{}_dstoff", change.original.id)
        } else {
            change.original.id.clone()
        };
        if read().as_ref() != Some(&current)
            || !set(&argument)
            || read().as_ref() != Some(&change.original)
        {
            return Err("恢复原时区失败，已保留恢复记录".into());
        }
        Recovery::Restored
    } else {
        Recovery::Preserved
    };
    clear(folder)?;
    Ok(outcome)
}

fn clear(folder: &Path) -> Result<(), String> {
    fs::remove_file(folder.join(JOURNAL)).map_err(|_| "无法清理时区恢复记录".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn zone(id: &str, daylight_disabled: bool) -> Timezone {
        Timezone {
            id: id.to_owned(),
            daylight_disabled,
        }
    }

    #[test]
    fn backs_up_before_change_and_restores_original_dst_on_request() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path();
        let original = zone("Pacific Standard Time", true);
        let current = RefCell::new(original.clone());
        let read = || Some(current.borrow().clone());
        let apply_temporary = |target: &str| {
            let change = load(path).unwrap().unwrap();
            assert_eq!(change.original, original);
            assert_eq!(change.planned.as_deref(), Some(target));
            current.replace(zone(target, false));
            true
        };
        assert!(apply_with(
            path,
            &original,
            "Eastern Standard Time",
            read,
            apply_temporary
        )
        .unwrap());
        let restore_original = |target: &str| {
            assert_eq!(target, "Pacific Standard Time_dstoff");
            current.replace(original.clone());
            true
        };
        assert_eq!(
            reconcile_with(path, true, read, restore_original).unwrap(),
            Recovery::Restored
        );
        assert_eq!(*current.borrow(), original);
        assert!(!pending(path));
    }

    #[test]
    fn preserves_a_later_manual_timezone_change() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path();
        let original = zone("Pacific Standard Time", false);
        let current = RefCell::new(original.clone());
        let read = || Some(current.borrow().clone());
        apply_with(path, &original, "Eastern Standard Time", read, |target| {
            current.replace(zone(target, false));
            true
        })
        .unwrap();
        current.replace(zone("Central Standard Time", false));
        let result = reconcile_with(path, true, read, |_| panic!("overwrote manual change"));
        assert_eq!(result.unwrap(), Recovery::Preserved);
        assert!(!pending(path));
    }

    #[test]
    fn recovers_a_planned_change_after_interruption_and_retains_failed_retries() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path();
        let original = zone("Pacific Standard Time", false);
        let current = RefCell::new(original.clone());
        let read = || Some(current.borrow().clone());
        assert!(
            apply_with(path, &original, "Eastern Standard Time", read, |target| {
                current.replace(zone(target, false));
                false
            })
            .is_err()
        );
        assert!(reconcile_with(path, true, read, |_| false).is_err());
        assert!(pending(path));
        assert_eq!(
            reconcile_with(path, true, read, |target| {
                assert_eq!(target, original.id);
                current.replace(original.clone());
                true
            })
            .unwrap(),
            Recovery::Restored
        );
        assert!(!pending(path));
    }

    #[test]
    fn keeping_the_current_timezone_clears_a_legacy_backup_without_writing_windows() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path();
        fs::write(
            path.join(JOURNAL),
            r#"{
            "original":{"id":"China Standard Time","daylight_disabled":false},
            "applied":{"id":"Eastern Standard Time","daylight_disabled":false},
            "planned":null,
            "saw_claude":true
        }"#,
        )
        .unwrap();
        assert_eq!(
            reconcile_with(
                path,
                false,
                || panic!("unneeded read"),
                |_| panic!("unexpected write")
            )
            .unwrap(),
            Recovery::Preserved
        );
        assert!(!pending(path));
    }

    #[test]
    fn skips_a_repair_if_the_timezone_changed_after_planning() {
        let folder = tempfile::tempdir().unwrap();
        assert!(apply_with(
            folder.path(),
            &zone("China Standard Time", false),
            "Eastern Standard Time",
            || Some(zone("Pacific Standard Time", false)),
            |_| panic!("overwrote a newer setting"),
        )
        .is_err());
        assert!(!pending(folder.path()));
    }

    #[test]
    fn leaves_windows_alone_if_journal_cannot_be_written() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("not-a-directory");
        fs::write(&path, "").unwrap();
        let setter_called = Cell::new(false);
        let result = apply_with(
            &path,
            &zone("Pacific Standard Time", false),
            "Eastern Standard Time",
            || Some(zone("Pacific Standard Time", false)),
            |_| {
                setter_called.set(true);
                true
            },
        );
        assert!(result.is_err());
        assert!(!setter_called.get());
    }
}
