use proptest::prelude::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn sync(source: &Path, destination: &Path, flags: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg(format!("{}/", source.display()))
        .arg(destination)
        .args(["--no-hooks", "-t", "--checksum", "--delete", "--json"])
        .args(flags)
        .output()
        .unwrap()
}

fn write_tree(root: &Path, files: &BTreeMap<String, Vec<u8>>) {
    for (relative, data) in files {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(1_700_000_000, 0))
            .unwrap();
    }
}

fn contents(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn visit(root: &Path, directory: &Path, entries: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                visit(root, &path, entries);
            } else {
                assert!(entry.file_type().unwrap().is_file());
                entries.insert(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_owned(),
                    fs::read(&path).unwrap(),
                );
            }
        }
    }
    let mut entries = BTreeMap::new();
    visit(root, root, &mut entries);
    entries
}

proptest! {
    // Each case drives three real CLI runs. Use larger randomized suites for
    // pure logic, not hundreds of external invocations with equivalent inputs.
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn cli_mirror_matches_reference_model(
        rows in prop::collection::vec((0usize..3, any::<bool>(), prop::option::of(any::<u8>()), prop::option::of(any::<u8>())), 1..20),
    ) {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source");
        let destination = fixture.path().join("destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        let mut src = BTreeMap::new();
        let mut old = BTreeMap::new();
        let mut expected = BTreeMap::new();
        for (i, (depth, protected, source_byte, destination_byte)) in rows.into_iter().enumerate() {
            let branch = if depth == 0 { String::new() } else { format!("branch-{}/{}", i % 3, "nested/".repeat(depth - 1)) };
            let name = format!("{branch}{}-{i}", if protected { "keep" } else { "sync" });
            if let Some(byte) = source_byte {
                src.insert(name.clone(), vec![byte]);
            }
            if let Some(byte) = destination_byte {
                old.insert(name.clone(), vec![byte]);
            }
            // Filtered names retain the destination state. Selected names
            // mirror the source, including when absent or checksum-different.
            if let Some(byte) = if protected { destination_byte } else { source_byte } {
                expected.insert(name, vec![byte]);
            }
        }
        write_tree(&source, &src);
        write_tree(&destination, &old);
        let options = ["--exclude=keep-*", "--force-delete"];
        let preview = sync(&source, &destination, &[&options[..], &["--dry-run"]].concat());
        prop_assert!(preview.status.success(), "{}", String::from_utf8_lossy(&preview.stderr));
        prop_assert_eq!(contents(&destination), old);
        let run = sync(&source, &destination, &options);
        prop_assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
        prop_assert_eq!(contents(&destination), expected.clone());
        let again = sync(&source, &destination, &options);
        prop_assert!(again.status.success(), "{}", String::from_utf8_lossy(&again.stderr));
        let summary = String::from_utf8_lossy(&again.stdout).lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|event| event["type"] == "summary").expect("missing JSON summary");
        for field in ["files_created", "files_updated", "files_deleted", "bytes_transferred"] {
            prop_assert_eq!(&summary[field], &serde_json::json!(0));
        }
        prop_assert_eq!(contents(&destination), expected);
        prop_assert_eq!(contents(&source), src);
    }
}

#[test]
fn delete_threshold_refuses_the_entire_plan_before_writes() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let destination = fixture.path().join("destination");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    let src = BTreeMap::from([("new".into(), b"not published".to_vec())]);
    // Retain the old generated regression's one source and two extra names.
    let old = BTreeMap::from([
        ("old-a".into(), b"not deleted".to_vec()),
        ("old-b".into(), b"also not deleted".to_vec()),
    ]);
    write_tree(&source, &src);
    write_tree(&destination, &old);
    let result = sync(&source, &destination, &["--max-delete=0%"]);
    assert!(!result.status.success());
    let diagnostic = String::from_utf8_lossy(&result.stderr);
    assert!(diagnostic.contains("threshold"), "{diagnostic}");
    assert_eq!(contents(&destination), old);
    assert_eq!(contents(&source), src);
}
