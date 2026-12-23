use crate::receiver::progress_handler::{PlaybackProgress, parse_progress};

#[test]
fn test_parse_progress() {
    let body = "progress: 1000/1346050/7939000\r\n";
    let progress = parse_progress(body).unwrap();

    assert!((progress.start - 0.0).abs() < 0.01);
    assert!((progress.current - 30.5).abs() < 0.01);
    assert!((progress.end - 180.0).abs() < 0.01);
}

#[test]
fn progress_handles_wrapping_timestamps() {
    let start = u32::MAX - 44_099;
    let body = format!("progress: {start}/44100/132300");
    let progress = parse_progress(&body).unwrap();
    assert!((progress.current - 2.0).abs() < 0.01);
    assert!((progress.end - 4.0).abs() < 0.01);
}

#[test]
fn test_progress_percentage() {
    let progress = PlaybackProgress {
        start: 0.0,
        current: 60.0,
        end: 120.0,
    };

    assert!((progress.percentage() - 0.5).abs() < 0.01);
}
