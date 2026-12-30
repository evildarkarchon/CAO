//! The Log tab is fed directly by the Application Log sink, so rotating the
//! live HTML file does not truncate the rows shown in the window; instead, the
//! tab retains the newest [`ApplicationLog::MAX_FEED_ROWS`] rows across the
//! session.
//!
//! Like `log_tab.rs`, this installs the process's `log` sink and runs the
//! testing backend's event loop, both once per process, hence one test.

mod common;

use std::path::Path;
use std::sync::Arc;

use cao_gui::ui::{LogRow, LogTab};
use cao_gui::{App, ApplicationLog};
use common::*;
use slint::{ComponentHandle, Model};

fn rows(app: &App) -> Vec<LogRow> {
    app.window().global::<LogTab>().get_rows().iter().collect()
}

fn read(path: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned()
}

#[test]
fn the_log_tab_keeps_the_rows_from_before_the_log_file_rotated() {
    i_slint_backend_testing::init_integration_test_with_mock_time();
    let app_dir = app_dir("log_tab_rotation");
    let log = cao_gui::bootstrap_log(&app_dir).unwrap();
    log::warn!("a startup record");
    let (app, _desktop) = open_with_log(&app_dir, Arc::clone(&log));
    pump();

    // Well past two files' worth, so the live file rolls at least twice.
    let filler = "x".repeat(1_000);
    let records = 2 * ApplicationLog::MAX_FILE_SIZE as usize / filler.len();
    for n in 0..records {
        log::info!("record {n} {filler}");
    }
    pump();

    let live = log.current_path();
    let stem = live.file_stem().unwrap().to_str().unwrap();
    let first_chunk = live.with_file_name(format!("{stem}.1.html"));
    let second_chunk = live.with_file_name(format!("{stem}.2.html"));
    assert!(read(&first_chunk).contains("a startup record"));
    assert!(!read(&second_chunk).contains("a startup record"));
    assert!(!read(&live).contains("a startup record"));
    assert!(read(&live).contains(&format!("record {} ", records - 1)));

    let shown = rows(&app);
    assert_eq!(shown.len(), 1 + records);
    assert!(
        shown[0].text.ends_with("a startup record"),
        "{:?}",
        shown[0]
    );
    assert!(
        shown[records]
            .text
            .contains(&format!("record {} ", records - 1)),
        "{:?}",
        shown[records]
    );

    // Past `MAX_FEED_ROWS` over several drains, the oldest go first.
    for batch in 0..2 {
        for n in 0..ApplicationLog::MAX_FEED_ROWS / 2 {
            log::info!("batch {batch} row {n}");
        }
        pump();
    }
    let shown = rows(&app);
    assert_eq!(shown.len(), ApplicationLog::MAX_FEED_ROWS);
    assert!(shown[0].text.ends_with("batch 0 row 0"), "{:?}", shown[0]);
    assert!(
        shown[ApplicationLog::MAX_FEED_ROWS - 1]
            .text
            .ends_with(&format!(
                "batch 1 row {}",
                ApplicationLog::MAX_FEED_ROWS / 2 - 1
            )),
        "{:?}",
        shown[ApplicationLog::MAX_FEED_ROWS - 1]
    );
}
