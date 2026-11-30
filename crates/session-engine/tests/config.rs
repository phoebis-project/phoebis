//! The limits the bootstrap file carries, and the policy a pool row carries with its bounds.
use phoebis_session_engine::{KeepaliveLimits, KeepalivePolicy, PolicyError};
use serde_json::json;

#[test]
fn limits_and_policies_outside_their_bounds_are_refused() {
    assert!(
        serde_json::from_str::<KeepaliveLimits>(r#"{"probe_enabled":true}"#).is_err(),
        "unknown fields reject the block"
    );

    let policy = |f: fn(&mut KeepalivePolicy)| {
        let mut p = KeepalivePolicy::default();
        f(&mut p);
        p
    };
    assert_eq!(
        policy(|p| p.enabled = true).validate(299),
        Err(PolicyError::AffinityTooShort)
    );
    assert_eq!(
        policy(|p| p.enabled = true).validate(0),
        Err(PolicyError::AffinityTooShort)
    );
    assert_eq!(policy(|p| p.enabled = true).validate(300), Ok(()));
    assert_eq!(
        policy(|p| p.max_idle_seconds = 31_536_001).validate_fields(),
        Err(PolicyError::OutOfRange {
            field: "max_idle_seconds",
            min: 0,
            max: 31_536_000,
            value: 31_536_001
        })
    );
    assert_eq!(
        policy(|p| p.max_idle_seconds = 0).validate_fields(),
        Ok(()),
        "a zero idle window is the break-even"
    );
    let parked = |seconds| {
        KeepalivePolicy {
            max_parked_seconds: Some(seconds),
            ..KeepalivePolicy::default()
        }
        .validate_fields()
    };
    assert_eq!(
        parked(59),
        Err(PolicyError::OutOfRange {
            field: "max_parked_seconds",
            min: 60,
            max: 604_800,
            value: 59
        })
    );
    assert_eq!(parked(60), Ok(()));
    assert_eq!(parked(604_800), Ok(()));
    assert_eq!(
        parked(604_801),
        Err(PolicyError::OutOfRange {
            field: "max_parked_seconds",
            min: 60,
            max: 604_800,
            value: 604_801
        })
    );
    let horizon = |seconds| {
        KeepalivePolicy {
            scheduled_horizon_seconds: Some(seconds),
            ..KeepalivePolicy::default()
        }
        .validate_fields()
    };
    assert_eq!(
        horizon(59),
        Err(PolicyError::OutOfRange {
            field: "scheduled_horizon_seconds",
            min: 60,
            max: 604_800,
            value: 59
        })
    );
    assert_eq!(horizon(60), Ok(()));
    assert_eq!(horizon(604_800), Ok(()));
    assert_eq!(
        horizon(604_801),
        Err(PolicyError::OutOfRange {
            field: "scheduled_horizon_seconds",
            min: 60,
            max: 604_800,
            value: 604_801
        })
    );
    assert_eq!(
        KeepalivePolicy::parse(&json!({"max_parked_seconds": 59}))
            .unwrap_err()
            .to_string(),
        "keepalive.max_parked_seconds must be between 60 and 604800, not 59"
    );
    assert!(
        matches!(
            KeepalivePolicy::parse(&json!({"enabled": true, "affinity_mode": "session"})),
            Err(PolicyError::Shape(_))
        ),
        "the dropped Go field is unknown"
    );
    let removed = KeepalivePolicy::parse(&json!({"enabled": true, "lead_seconds_5m": 90}))
        .unwrap_err()
        .to_string();
    assert!(
        removed.starts_with("keepalive is not a policy object: unknown field `lead_seconds_5m`"),
        "a removed field is refused as any unknown field: {removed}"
    );
    assert!(matches!(
        KeepalivePolicy::parse(&json!([])),
        Err(PolicyError::Shape(_))
    ));
    assert!(
        matches!(
            KeepalivePolicy::parse(&json!({"scheduled_horizon_seconds": 0})),
            Err(PolicyError::OutOfRange { .. })
        ),
        "parse applies the field bounds"
    );
    assert_eq!(
        KeepalivePolicy::parse(&json!({"max_parked_seconds": null})),
        Ok(KeepalivePolicy::default()),
        "a null ceiling is the break-even"
    );
}

#[test]
fn a_stored_policy_with_removed_names_reads_as_the_four_fields_and_one_out_of_bounds_reads_as_off()
{
    assert_eq!(KeepalivePolicy::from_json("{}"), KeepalivePolicy::default());
    assert_eq!(
        KeepalivePolicy::from_json(r#"{"enabled":true,"lead_seconds_5m":90}"#),
        KeepalivePolicy {
            enabled: true,
            ..KeepalivePolicy::default()
        },
        "a removed name is ignored and the row stays on"
    );
    assert_eq!(
        KeepalivePolicy::from_json(
            r#"{"enabled":true,"lead_seconds_5m":0,"max_idle_seconds":900,"max_parked_seconds":7200,"scheduled_horizon_seconds":86400}"#
        ),
        KeepalivePolicy {
            enabled: true,
            max_idle_seconds: 900,
            max_parked_seconds: Some(7_200),
            scheduled_horizon_seconds: Some(86_400),
        },
        "the four known members keep their stored values, whatever the removed ones held"
    );
    assert_eq!(
        KeepalivePolicy::read(r#"{"enabled":true,"probe_enabled":true}"#).map(|p| p.enabled),
        Ok(true),
        "the stored read keeps the four members and ignores the rest"
    );
    assert_eq!(
        KeepalivePolicy::from_json(r#"{"enabled":true,"max_parked_seconds":30}"#),
        KeepalivePolicy::default(),
        "a stored value outside its bounds turns the row off"
    );
    assert!(matches!(
        KeepalivePolicy::read(r#"{"enabled":true,"max_parked_seconds":30}"#),
        Err(PolicyError::OutOfRange {
            field: "max_parked_seconds",
            ..
        })
    ));
    assert_eq!(
        KeepalivePolicy::from_json(r#"{"enabled":"yes"}"#),
        KeepalivePolicy::default(),
        "a known member of the wrong type turns the row off"
    );
    assert_eq!(
        KeepalivePolicy::from_json("not json"),
        KeepalivePolicy::default()
    );
    assert_eq!(
        KeepalivePolicy::from_json("[true]"),
        KeepalivePolicy::default(),
        "a stored value that is not an object turns the row off"
    );
}
