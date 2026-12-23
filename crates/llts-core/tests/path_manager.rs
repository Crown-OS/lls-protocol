#![allow(
    clippy::unwrap_used,
    reason = "a test that fails a precondition should fail loudly"
)]

use core::time::Duration;

use llts_core::clock::Instant;
use llts_core::session::{PathConfirmation, PathId, PathManager};

const START: Instant = Instant::SESSION_START;

#[test]
fn a_single_path_session_replaces_its_candidate_and_migrates() {
    let mut paths = PathManager::new(PathId(0));
    let first = paths.begin_validation(PathId(1), START);
    let second = paths.begin_validation(PathId(2), START);

    assert_eq!(paths.confirm(first.path, first.token), None);
    assert_eq!(
        paths.confirm(second.path, second.token),
        Some(PathConfirmation::Switched(PathId(2)))
    );
    assert_eq!(paths.active(), PathId(2));
}

#[test]
fn a_multipath_session_validates_candidates_side_by_side() {
    let mut paths = PathManager::new(PathId(0));
    paths.set_max_paths(3);
    let first = paths.observe_arrival(PathId(1), START).unwrap();
    let second = paths.observe_arrival(PathId(2), START).unwrap();

    assert_eq!(
        paths.confirm(second.path, second.token),
        Some(PathConfirmation::Added(PathId(2)))
    );
    assert_eq!(
        paths.confirm(first.path, first.token),
        Some(PathConfirmation::Added(PathId(1)))
    );
    assert_eq!(paths.active(), PathId(0));
    assert!(paths.is_validated(PathId(1)) && paths.is_validated(PathId(2)));
    assert_eq!(paths.observe_arrival(PathId(1), START), None);
    assert_eq!(paths.observe_arrival(PathId(2), START), None);
    assert_eq!(paths.validating(), None);
}

#[test]
fn a_full_multipath_session_challenges_no_more_candidates() {
    let mut paths = PathManager::new(PathId(0));
    paths.set_max_paths(2);
    let challenge = paths.observe_arrival(PathId(1), START).unwrap();
    paths.confirm(challenge.path, challenge.token);

    assert_eq!(paths.observe_arrival(PathId(3), START), None);
}

#[test]
fn every_pending_challenge_is_retried_on_its_own() {
    let mut paths = PathManager::new(PathId(0));
    paths.set_max_paths(3);
    paths.observe_arrival(PathId(1), START);
    paths.observe_arrival(PathId(2), START);
    let later = START.saturating_add(Duration::from_millis(250));

    let mut retried = Vec::new();
    while let Some(challenge) = paths.poll(later) {
        retried.push(challenge.path);
    }
    assert_eq!(retried, vec![PathId(1), PathId(2)]);
    assert_eq!(paths.poll(later), None);
}

#[test]
fn promotion_swaps_roles_and_removal_forgets_a_path() {
    let mut paths = PathManager::new(PathId(0));
    paths.set_max_paths(2);
    let challenge = paths.observe_arrival(PathId(1), START).unwrap();
    paths.confirm(challenge.path, challenge.token);

    assert!(paths.promote(PathId(1)));
    assert_eq!(paths.active(), PathId(1));
    assert_eq!(paths.secondaries().collect::<Vec<_>>(), vec![PathId(0)]);
    assert!(paths.remove(PathId(0)));
    assert!(!paths.is_validated(PathId(0)));
    assert!(!paths.remove(PathId(1)), "the active path stays");
}

#[test]
fn lowering_the_limit_forgets_what_no_longer_fits() {
    let mut paths = PathManager::new(PathId(0));
    paths.set_max_paths(3);
    let challenge = paths.observe_arrival(PathId(1), START).unwrap();
    paths.confirm(challenge.path, challenge.token);
    paths.observe_arrival(PathId(2), START);

    paths.set_max_paths(1);
    assert!(!paths.is_validated(PathId(1)));
    assert_eq!(paths.validating(), Some(PathId(2)));
    assert_eq!(paths.max_paths(), 1);
}
