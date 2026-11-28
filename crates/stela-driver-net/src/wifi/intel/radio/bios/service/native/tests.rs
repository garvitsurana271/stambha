// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright (C) 2026 Stela contributors
use super::*;
use crate::firmware::HandoffProvider;
use crate::wifi::intel::platform::Stage;

static EMPTY: HandoffProvider<'static> = HandoffProvider::new(None);

fn bios(observations: Observations) -> NativeBios {
    // SAFETY: no session, so nothing is evaluated.
    unsafe { NativeBios::new(None, None, &EMPTY, observations) }
}

#[test]
fn every_request_names_the_method_iwlwifi_evaluates() {
    for (request, name) in [
        (Request::Glai, Some("GLAI")),
        (Request::WideBandwidth, Some("WBEM")),
        (Request::ExternalClock, Some("ECKV")),
        (Request::Country, Some("WRDD")),
        (Request::PowerTable(Variable::Wrds), Some("WRDS")),
        (Request::PowerTable(Variable::Ewrd), Some("EWRD")),
        (Request::PowerTable(Variable::Wgds), Some("WGDS")),
        (Request::PowerTable(Variable::Ppag), Some("PPAG")),
        (Request::PowerTable(Variable::Wtas), Some("WTAS")),
        (Request::Dsm(3), None),
    ] {
        assert_eq!(method(request), Ok(name), "{request:?}");
    }
    assert_eq!(
        method(Request::PowerTable(Variable::Splc)),
        Err(IoError::Unavailable)
    );
}

#[test]
fn evaluated_objects_and_statuses_keep_what_the_parsers_read() {
    assert_eq!(
        object(Value::Package(alloc::vec![
            Value::Integer(2),
            Value::Buffer(alloc::vec![1, 2]),
            Value::String(b"x".to_vec()),
        ])),
        Object::Package(alloc::vec![
            Object::Integer(2),
            Object::Buffer(alloc::vec![1, 2]),
            Object::Other,
        ])
    );
    assert_eq!(status(acpi::NOT_FOUND), IoError::NotFound);
    assert_eq!(status(acpi::LIMIT), IoError::BoundExceeded);
    assert_eq!(status(acpi::Error(0x3003)), IoError::Failed(0x3003));
}

#[test]
fn variables_follow_what_boot_observed_and_no_namespace_is_unavailable() {
    let mut observations = Observations::default();
    observations.set(
        Variable::Wrds,
        Observation::Absent {
            stage: Stage::Probe,
            status: platform::NOT_FOUND,
            reported_bytes: None,
        },
    );
    observations.set(
        Variable::Ewrd,
        Observation::Failed {
            stage: Stage::Read,
            status: 7,
            reported_bytes: None,
        },
    );
    let mut bios = bios(observations);
    assert_eq!(bios.variable(Variable::Wrds), Err(IoError::NotFound));
    assert_eq!(bios.variable(Variable::Ewrd), Err(IoError::Failed(7)));
    assert_eq!(bios.variable(Variable::Wgds), Err(IoError::Unavailable));
    assert_eq!(bios.evaluate(Request::Glai), Err(IoError::Unavailable));
    assert_eq!(bios.dmi_identity(), Err(IoError::Unavailable));
}

#[test]
fn smbios_strings_lose_their_terminator() {
    assert_eq!(
        text(Field::Value(b"Dell Inc.\0")).as_deref(),
        Some("Dell Inc.")
    );
    assert_eq!(text(Field::Absent), None);
    assert_eq!(text(Field::NotObserved), None);
}

#[test]
fn prefetch_evaluates_named_methods_and_advertised_dsm_functions_once() {
    let mut evaluated = Vec::new();
    let dsm_mask = (1u64 << 0) | (1 << 1) | (1 << 4) | (1 << 5) | (1 << 11);
    let cached = prefetch(|request| {
        evaluated.push(request);
        match request {
            Request::Glai => Ok(Object::Integer(1)),
            Request::Country => Err(IoError::Failed(0x1001)),
            Request::Dsm(0) => Ok(Object::Integer(dsm_mask)),
            Request::Dsm(1) => Ok(Object::Integer(0xaa)),
            Request::Dsm(4) => Ok(Object::Buffer(alloc::vec![4, 0, 0, 0])),
            Request::Dsm(11) => Ok(Object::Integer(0xbb)),
            _ => Err(IoError::NotFound),
        }
    });

    assert_eq!(
        evaluated,
        alloc::vec![
            Request::Glai,
            Request::WideBandwidth,
            Request::ExternalClock,
            Request::Country,
            Request::PowerTable(Variable::Wrds),
            Request::PowerTable(Variable::Ewrd),
            Request::PowerTable(Variable::Wgds),
            Request::PowerTable(Variable::Ppag),
            Request::PowerTable(Variable::Wtas),
            Request::Dsm(0),
            Request::Dsm(1),
            Request::Dsm(4),
            Request::Dsm(11),
        ]
    );

    let mut bios = NativeBios {
        has_companion: true,
        namespace: true,
        cached,
        firmware: &EMPTY,
        observations: Observations::default(),
    };
    assert_eq!(bios.evaluate(Request::Glai), Ok(Object::Integer(1)));
    assert_eq!(
        bios.evaluate(Request::Country),
        Err(IoError::Failed(0x1001))
    );
    assert_eq!(bios.evaluate(Request::Dsm(1)), Ok(Object::Integer(0xaa)));
    assert_eq!(bios.evaluate(Request::Dsm(2)), Err(IoError::NotFound));
    assert_eq!(
        bios.evaluate(Request::PowerTable(Variable::Splc)),
        Err(IoError::Unavailable)
    );
}

#[test]
fn missing_companion_with_available_namespace_returns_not_found() {
    let mut bios = NativeBios {
        has_companion: false,
        namespace: true,
        cached: Vec::new(),
        firmware: &EMPTY,
        observations: Observations::default(),
    };
    assert_eq!(bios.evaluate(Request::Glai), Err(IoError::NotFound));
    assert_eq!(bios.evaluate(Request::Dsm(0)), Err(IoError::NotFound));
}
