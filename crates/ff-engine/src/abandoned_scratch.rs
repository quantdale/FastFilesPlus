//! Removes scratch files that an earlier engine could not delete because it was ended early.

use std::path::Path;

/// The process that wrote `name`, or `None` when it is not one of our scratch files.
///
/// Matches `fastfiles.recon.<kind>.<pid>.<seq>.tmp` and `fastfiles.ffidx.tmp.<pid>.<seq>`.
fn scratch_owner(name: &str) -> Option<u32> {
    let parts: Vec<&str> = name.split('.').collect();
    let (pid, seq) = match parts.as_slice() {
        ["fastfiles", "recon", _, pid, seq, "tmp"] | ["fastfiles", "ffidx", "tmp", pid, seq] => {
            (pid, seq)
        }
        _ => return None,
    };
    seq.parse::<u64>().ok()?;
    pid.parse().ok()
}

/// Deletes scratch files in `dir` whose process has ended, and returns how many it removed.
/// Files of this process and of any running one are left alone.
pub fn remove_abandoned_scratch(dir: &Path, is_process_alive: impl Fn(u32) -> bool) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter(|entry| {
            let name = entry.file_name();
            name.to_str()
                .and_then(scratch_owner)
                .is_some_and(|pid| pid != std::process::id() && !is_process_alive(pid))
        })
        .filter(|entry| std::fs::remove_file(entry.path()).is_ok())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_scratch_of_ended_processes_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let own = format!("fastfiles.recon.seen.{}.1.tmp", std::process::id());
        let kept = [
            "fastfiles.db",
            "fastfiles.db-wal",
            "fastfiles.ffidx",
            "fastfiles.recon.seen.7.1.tmp",
            "fastfiles.ffidx.tmp.7.1",
            "fastfiles.recon.notes.txt",
            "fastfiles.recon.seen.x.1.tmp",
            "settings.json",
            own.as_str(),
        ];
        let abandoned = ["fastfiles.recon.seen.9.3.tmp", "fastfiles.ffidx.tmp.9.2"];
        for name in kept.iter().chain(&abandoned) {
            std::fs::write(dir.path().join(name), b"x").expect("write");
        }

        assert_eq!(remove_abandoned_scratch(dir.path(), |pid| pid == 7), 2);
        for name in kept {
            assert!(dir.path().join(name).exists(), "{name} was removed");
        }
        for name in abandoned {
            assert!(!dir.path().join(name).exists(), "{name} is still there");
        }
    }
}
