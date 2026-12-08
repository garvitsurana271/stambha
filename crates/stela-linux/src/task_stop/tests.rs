use super::*;
use alloc::format;

#[track_caller]
fn stop(reason: &'static str, detail: Detail) -> Stop {
    Stop {
        reason,
        detail,
        location: Location::caller(),
    }
}

#[test]
fn a_stop_names_its_reason_value_and_line() {
    let line = line!() + 1;
    let begun = stop(
        "the new child's task record was refused",
        Detail::Signed("errno", -12),
    );
    assert_eq!(
        format!("{begun}"),
        format!(
            "Linux task check failed: the new child's task record was refused (errno -12) at {}:{line}",
            file!()
        )
    );
}

#[test]
fn each_detail_reads_as_its_kind() {
    let shown = |detail| {
        let text = format!("{}", stop("a check failed", detail));
        let (before, _) = text
            .split_once(" at ")
            .expect("the line follows the reason");
        alloc::string::String::from(before)
    };
    assert_eq!(
        shown(Detail::None),
        "Linux task check failed: a check failed"
    );
    assert_eq!(
        shown(Detail::Value("phase", 3)),
        "Linux task check failed: a check failed (phase 0x3)"
    );
    assert_eq!(
        shown(Detail::Signed("status", -1)),
        "Linux task check failed: a check failed (status -1)"
    );
    assert_eq!(
        shown(Detail::Text("state", "begin failure")),
        "Linux task check failed: a check failed (state begin failure)"
    );
    assert_eq!(
        shown(Detail::Work("error", WorkError::WrongCpu)),
        "Linux task check failed: a check failed (error WrongCpu)"
    );
}

#[test]
fn a_corrupt_context_detail_names_the_line_that_refused_it() {
    let line = line!() + 1;
    let error = WorkError::corrupt();
    let text = format!(
        "{}",
        stop("a loan was refused", Detail::Work("error", error))
    );
    assert!(
        text.contains(&format!("(error CorruptContext at {}:{line})", file!())),
        "{text}"
    );
}

#[test]
fn the_first_stop_is_kept_and_a_later_one_is_not() {
    let first = FirstStop::new();
    assert_eq!(first.get(), None);
    let earlier = stop("the first check failed", Detail::Value("flags", 4));
    let later = stop("a later check failed", Detail::None);
    assert!(first.record(earlier));
    assert!(!first.record(later));
    assert_eq!(first.get(), Some(earlier));
}

#[test]
fn the_stop_line_starts_with_its_reason_within_the_screens_200_characters() {
    // The next start's screen shows the stop's first 200 characters
    // (stela_boot_core::stop_record::carried_notice): the reason leads the
    // engine's line, before its registers and stack.
    let text = format!(
        "{}",
        stop(
            "a managed job's child was born twice",
            Detail::Value("first generation", u64::MAX)
        )
    );
    let reason_end = text.find(" at ").expect("the line follows the reason");
    assert!(reason_end < 200, "{text}");
}
