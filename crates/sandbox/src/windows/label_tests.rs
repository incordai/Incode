//! Low labels for a run-pool run: what counts as labelled, what is put back, and live on real folders.

use super::*;

/// A fresh folder of the test's own, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path =
            std::env::temp_dir().join(format!("insbx-label-{name}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&path).expect("scratch");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn only_an_inheritable_low_no_write_up_label_counts() {
    assert!(is_low_inheritable("S:(ML;OICI;NW;;;LW)"));
    assert!(is_low_inheritable("S:AI(ML;OICIID;NW;;;LW)"));
    assert!(is_low_inheritable("S:(ML;CIOI;NWNR;;;S-1-16-4096)"));
    assert!(!is_low_inheritable(""));
    assert!(
        !is_low_inheritable("S:(ML;;NW;;;LW)"),
        "not inherited by what is beneath"
    );
    assert!(!is_low_inheritable("S:(ML;OICI;NW;;;ME)"), "medium");
}

#[test]
fn the_label_put_back_keeps_only_what_the_folder_had_of_its_own() {
    assert_eq!(restored(""), "S:");
    assert_eq!(
        restored("S:AI(ML;OICIID;NW;;;LW)"),
        "S:",
        "an inherited label comes back from the parent"
    );
    assert_eq!(
        restored("S:(ML;OICI;NW;;;LW)"),
        "S:(ML;OICI;NW;;;LW)",
        "the owner's own Low label stays"
    );
    assert_eq!(
        restored("S:PAI(ML;OICI;NWNR;;;ME)"),
        "S:P(ML;OICI;NWNR;;;ME)"
    );
}

/// Live: the folder and what is made in it afterwards are Low while the run holds it; its label is put back after.
#[test]
fn a_run_labels_its_folder_low_and_puts_it_back() {
    let records = Scratch::new("records");
    let folder = Scratch::new("root");
    let before = label_sddl(&folder.0).expect("label");
    assert!(!is_low_inheritable(&before));
    {
        let _lease =
            LabelLease::acquire_in(&records.0, std::slice::from_ref(&folder.0)).expect("acquire");
        assert!(is_low_inheritable(&label_sddl(&folder.0).expect("label")));
        let file = folder.0.join("made-during-the-run.txt");
        std::fs::write(&file, "x").expect("write");
        assert!(
            label_sddl(&file).expect("file label").contains("LW"),
            "a new file inherits the Low label"
        );
    }
    assert_eq!(own(&folder.0), restored(&before));
    assert!(!label_sddl(&folder.0).expect("label").contains("LW"));
    assert!(!label_sddl(&folder.0.join("made-during-the-run.txt"))
        .expect("file")
        .contains("LW"));
    assert_eq!(
        std::fs::read_dir(&records.0).expect("records").count(),
        0,
        "no record left"
    );
}

/// What a folder's label is of its own (Windows may add an auto-inherit flag when a label is set back).
fn own(path: &Path) -> String {
    restored(&label_sddl(path).expect("label"))
}

/// Live: two runs on one folder; the first to end leaves it Low for the other, the last puts it back.
#[test]
fn a_shared_folder_stays_low_until_its_last_run_ends() {
    let records = Scratch::new("records-shared");
    let folder = Scratch::new("shared");
    let before = label_sddl(&folder.0).expect("label");
    let first = LabelLease::acquire_in(&records.0, std::slice::from_ref(&folder.0)).expect("first");
    let second =
        LabelLease::acquire_in(&records.0, std::slice::from_ref(&folder.0)).expect("second");
    drop(first);
    assert!(
        is_low_inheritable(&label_sddl(&folder.0).expect("label")),
        "still held by the second run"
    );
    drop(second);
    assert_eq!(own(&folder.0), restored(&before));
    assert!(!label_sddl(&folder.0).expect("label").contains("LW"));
}

/// Live: a run that died with its folder labelled is found dead by the next run's sweep, which puts the label back.
#[test]
fn a_crashed_runs_label_is_put_back_by_the_next_sweep() {
    let records = Scratch::new("records-crash");
    let folder = Scratch::new("crashed");
    let before = label_sddl(&folder.0).expect("label");
    // What a run that died mid-way leaves: its record, a holder whose mutex is gone, and the Low label.
    let key_dir = records.0.join(key(&folder.0));
    std::fs::create_dir_all(&key_dir).expect("record");
    std::fs::write(key_dir.join("path"), folder.0.to_string_lossy().as_bytes()).expect("path");
    std::fs::write(key_dir.join("previous"), &before).expect("previous");
    std::fs::write(key_dir.join("00000000deadbeef.holder"), "").expect("holder");
    set_label(&folder.0, LOW_LABEL).expect("low");
    sweep(&records.0);
    assert_eq!(own(&folder.0), restored(&before));
    assert!(!label_sddl(&folder.0).expect("label").contains("LW"));
    assert!(!key_dir.exists());
}
