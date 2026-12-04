//! Clipboard file descriptors and the seekable reader used by the Windows adapter.
#[path = "../src/clipboard_file_reader.rs"]
mod clipboard_file_reader;

use clipboard_file_reader::ClipboardFileReader;
use miopunch_native_probe::clipboard::{ClipboardError, FileSelectionEntry, FileSelectionManifest};
use std::{
    cell::Cell,
    io::{self, SeekFrom},
};

#[test]
fn metadata_and_seek_do_not_open_or_read_the_body() {
    let layout = FileSelectionManifest {
        entries: vec![
            FileSelectionEntry {
                path: "项目".into(),
                directory: true,
                size: 0,
            },
            FileSelectionEntry {
                path: "项目\\样式.txt".into(),
                directory: false,
                size: 5,
            },
        ],
    };
    let descriptors = FileSelectionManifest::from_wire(&layout.to_wire().unwrap()).unwrap();
    let size = descriptors.entries[1].size;
    let mut file = ClipboardFileReader::new(size);
    assert_eq!(file.seek(SeekFrom::End(0)).unwrap(), size);
    assert_eq!(file.seek(SeekFrom::Current(-3)).unwrap(), 2);
    assert!(file.seek(SeekFrom::Start(0)).is_ok());
    let calls = Cell::new(0);
    let mut records = [Some(b"ab".to_vec()), Some(b"cde".to_vec()), None].into_iter();
    let mut pull = || {
        calls.set(calls.get() + 1);
        Ok(records.next().expect("transfer ran past verified FIN"))
    };
    assert_eq!(
        file.read(&mut [], || panic!("empty read opened body"), &mut pull)
            .unwrap(),
        0
    );
    assert_eq!(calls.get(), 0);

    let mut head = [0; 2];
    assert_eq!(
        file.read(&mut head, tempfile::tempfile, &mut pull).unwrap(),
        2
    );
    assert_eq!(&head, b"ab");
    assert_eq!(calls.get(), 1);
    assert!(!file.verified());

    assert_eq!(file.seek(SeekFrom::End(-2)).unwrap(), 3);
    let mut tail = [0; 2];
    assert_eq!(
        file.read(&mut tail, || panic!("spool fetched twice"), &mut pull)
            .unwrap(),
        2
    );
    assert_eq!(&tail, b"de");
    assert_eq!(calls.get(), 3);
    assert!(file.verified());

    file.seek(SeekFrom::Start(0)).unwrap();
    let mut reread = [0; 5];
    assert_eq!(
        file.read(&mut reread, || panic!("rewind reopened body"), &mut pull)
            .unwrap(),
        5
    );
    assert_eq!(&reread, b"abcde");
    assert_eq!(calls.get(), 3);
}

#[test]
fn eof_does_not_open_or_fetch_a_body() {
    for (size, position) in [(0, 0), (5, 5), (5, u64::MAX)] {
        let mut reader = ClipboardFileReader::new(size);
        reader.seek(SeekFrom::Start(position)).unwrap();
        assert!(reader.at_eof());
        let mut output = [0; 1];
        assert_eq!(
            reader
                .read(
                    &mut output,
                    || panic!("EOF opened the spool"),
                    || panic!("EOF fetched the body"),
                )
                .unwrap(),
            0
        );
    }

    let mut reader = ClipboardFileReader::new(1);
    let mut output = [0; 1];
    let mut records = [Some(vec![42]), None].into_iter();
    assert_eq!(
        reader
            .read(&mut output, tempfile::tempfile, || Ok(records
                .next()
                .unwrap()))
            .unwrap(),
        1
    );
    assert!(reader.verified());
    assert_eq!(
        reader
            .read(
                &mut output,
                || panic!("read after completion opened the spool"),
                || panic!("read after completion fetched the body"),
            )
            .unwrap(),
        0
    );
}

#[test]
fn mid_read_failure_does_not_release_the_final_bytes_or_advance() {
    for error in [io::ErrorKind::InvalidData, io::ErrorKind::PermissionDenied] {
        let mut reader = ClipboardFileReader::new(4);
        let mut head = [0; 2];
        assert_eq!(
            reader
                .read(&mut head, tempfile::tempfile, || Ok(Some(b"ab".to_vec())))
                .unwrap(),
            2
        );
        let mut tail = [0; 2];
        let mut records = [Ok(Some(b"cd".to_vec())), Err(error.into())].into_iter();
        let aborted = reader.read(&mut tail, || unreachable!(), || records.next().unwrap());
        assert_eq!(aborted.unwrap_err().kind(), error);
        assert_eq!(tail, [0; 2]);
        assert_eq!(reader.seek(SeekFrom::Current(0)).unwrap(), 2);
        assert!(!reader.verified());
    }
}

#[test]
fn the_final_read_fails_without_verified_eof_even_at_exact_size() {
    for body in [b"abc".to_vec(), b"ab".to_vec()] {
        let mut file = ClipboardFileReader::new(3);
        let mut output = [0; 3];
        let mut once = Some(body);
        let error = file
            .read(&mut output, tempfile::tempfile, || {
                once.take().map_or_else(
                    || Err(io::ErrorKind::ConnectionReset.into()),
                    |chunk| Ok(Some(chunk)),
                )
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(
            output, [0; 3],
            "final Read copied bytes before verified EOF"
        );
        assert!(!file.verified());
    }
}

#[test]
fn explorer_paths_reject_device_aliases_and_unicode_name_collisions() {
    let file = |path: &str| FileSelectionEntry {
        path: path.into(),
        directory: false,
        size: 1,
    };
    FileSelectionManifest {
        entries: vec![file("ß.txt"), file("ss.txt")],
    }
    .validate()
    .unwrap();
    for entries in [
        vec![file("CON .txt")],
        vec![file("COM¹.bin")],
        vec![file("dir.")],
        vec![file("dir ")],
        vec![file("É.txt"), file("é.txt")],
        vec![file("Σ.txt"), file("ς.txt")],
    ] {
        assert_eq!(
            FileSelectionManifest { entries }.validate(),
            Err(ClipboardError::Protocol)
        );
    }
}
