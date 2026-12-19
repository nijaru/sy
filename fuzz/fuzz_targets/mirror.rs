#![no_main]

use libfuzzer_sys::fuzz_target;
use std::fs;
use sy::engine::{sync, Options};

fuzz_target!(|input: &[u8]| {
    let Some((&flags, entries)) = input.split_first() else {
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    // Suffix chains exercise collisions between copies and deferred deletions.
    let names = ["a", "a~", "a~~", "b", "b~", ".hidden", "with space"];
    let mut selected = Vec::new();
    for (&bits, name) in entries.iter().zip(names) {
        if bits & 1 != 0 {
            fs::write(src.join(name), [bits, 1]).unwrap();
            selected.push((name, bits));
        }
        if bits & 2 != 0 {
            fs::write(dst.join(name), [bits, 2]).unwrap();
        }
    }
    let options = Options {
        backup: flags & 1 != 0,
        delete: flags & 2 != 0,
        remove_source_files: flags & 4 != 0,
        ignore_times: true,
        ..Options::default()
    };
    let result = sync(&src, &dst, true, options.clone());
    if !options.backup {
        assert_eq!(result.error, None);
    }
    for (name, bits) in selected {
        if result.error.is_none() {
            assert_eq!(fs::read(dst.join(name)).unwrap(), [bits, 1]);
        }
        if options.remove_source_files && result.error.is_none() {
            assert!(!src.join(name).exists());
        } else {
            assert_eq!(fs::read(src.join(name)).unwrap(), [bits, 1]);
        }
    }
});
