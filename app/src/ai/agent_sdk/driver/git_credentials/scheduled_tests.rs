use super::*;

#[test]
fn due_github_refresh_retries_without_postponing_other_forges() {
    let boundary = Instant::now();
    let jitter = Duration::from_secs(3);
    let mut github = GitHubCadence::new(
        GitHubRefreshSeed {
            token: "initial".into(),
            boundary,
        },
        jitter,
    );
    let due = boundary + Duration::from_secs(8);
    let other_due = due + Duration::from_secs(30);
    let mut other = Cadence::new(other_due);
    assert_eq!(next_refresh(None, &other), (other_due, None));
    assert_eq!(next_refresh(Some(&github), &other), (due, Some(GITHUB)));

    let next_boundary = due + Duration::from_secs(6 * 60 * 60);
    assert!(!github.accept(Some("initial".into()), Some(next_boundary), due, jitter));
    github.cadence.finish_attempt(due, true);
    assert_eq!(
        next_refresh(Some(&github), &other),
        (other_due, Some(OTHER_FORGES))
    );
    other.finish_attempt(other_due, false);

    let first_retry = due + Duration::from_secs(60);
    assert_eq!(
        next_refresh(Some(&github), &other),
        (first_retry, Some(GITHUB))
    );
    assert!(!github.accept(
        Some("rotated".into()),
        Some(first_retry),
        first_retry,
        jitter
    ));
    github.cadence.finish_attempt(first_retry, true);
    let second_retry = first_retry + Duration::from_secs(120);
    assert!(!github.accept(None, None, second_retry, jitter));
    github.cadence.finish_attempt(second_retry, true);
    let last_retry = second_retry + Duration::from_secs(240);
    assert!(!github.accept(
        Some("rotated".into()),
        Some(next_boundary),
        last_retry,
        jitter
    ));
    github.cadence.finish_attempt(last_retry, true);
    assert_eq!(
        github.cadence.next,
        last_retry + Duration::from_secs(50 * 60)
    );
    assert_eq!(
        next_refresh(Some(&github), &other),
        (other_due + Duration::from_secs(50 * 60), Some(OTHER_FORGES)),
    );

    assert!(github.accept(
        Some("fresh".into()),
        Some(next_boundary),
        github.cadence.next,
        jitter
    ));
    assert_eq!(github.cadence.next, next_boundary + Duration::from_secs(8));
}
