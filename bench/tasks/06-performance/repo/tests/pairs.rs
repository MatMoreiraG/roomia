use nearpairs::count_close_pairs;

#[test]
fn small_cases() {
    assert_eq!(count_close_pairs(&[], 3, 0), 0);
    assert_eq!(count_close_pairs(&[5], 3, 0), 0);
    assert_eq!(count_close_pairs(&[1, 2, 3], 1, 1), 2);
    assert_eq!(count_close_pairs(&[1, 2, 3], 2, 1), 2);
    assert_eq!(count_close_pairs(&[1, 2, 3], 2, 2), 3);
    assert_eq!(count_close_pairs(&[7, 7, 7, 7], 10, 0), 6);
    assert_eq!(count_close_pairs(&[7, 7, 7, 7], 0, 100), 0);
}
