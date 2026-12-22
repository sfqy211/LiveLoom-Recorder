use super::*;
use model::Prediction;

fn sample(seconds: usize) -> Analysis {
    Analysis {
        duration_ms: seconds as u64 * 1000,
        scores: vec![
            Prediction {
                singing: 0.85,
                speech: 0.03
            };
            seconds
        ],
        speech: vec![0.02; seconds],
        music: vec![0.8; seconds],
        zip_windows: 0,
    }
}

#[test]
fn cutoff_accounts_for_partial_seconds_and_is_inclusive() {
    let mut input = sample(60);
    let hints = [Hint::default(); 60];
    assert_eq!(detect(&input, &hints, 60)[0].end_ms, 60_000);
    input.duration_ms = 59_999;
    assert!(detect(&input, &hints, 60).is_empty());
    assert_eq!(detect(&input, &hints, 45)[0].singing_ms, 59_999);
}

#[test]
fn merge_music_before_filtering_without_counting_it_as_vocals() {
    let mut input = sample(65);
    input.scores[24..41].fill(Prediction::default());
    let hints = [Hint::default(); 65];
    let songs = detect(&input, &hints, 60);
    assert_eq!(
        songs,
        [Song {
            start_ms: 0,
            end_ms: 65_000,
            singing_ms: 48_000,
            needs_review: false
        }]
    );
    input.music[24..41].fill(0.0);
    assert!(detect(&input, &hints, 60).is_empty());
}

#[test]
fn do_not_turn_brief_humming_or_sparse_vocals_into_a_song() {
    let mut input = sample(60);
    input.scores[12..48].fill(Prediction::default());
    assert!(detect(&input, &[Hint::default(); 60], 60).is_empty());
    assert!(detect(&sample(14), &[Hint::default(); 14], 60).is_empty());
}

#[test]
fn switch_blocks_the_short_interruption_merge_and_chat_is_auxiliary() {
    let mut input = sample(68);
    input.scores[30..38].fill(Prediction::default());
    input.speech[30..38].fill(0.7);
    let hints = subtitle_hints(
        "1\r\n00:00:31,000 --> 00:00:34,000\r\n下一首\r\n",
        &input.speech,
    )
    .unwrap();
    assert!(detect(&input, &hints, 60).is_empty());
    assert_eq!(detect(&input, &[Hint::default(); 68], 60).len(), 1);
    let talk = "1\n00:00:00,000 --> 00:00:50,000\n谢谢大家的灯牌\n";
    input.speech.fill(0.6);
    assert!(detect(&input, &subtitle_hints(talk, &input.speech).unwrap(), 60).is_empty());
    input.speech.fill(0.01);
    assert_eq!(
        detect(&input, &subtitle_hints(talk, &input.speech).unwrap(), 60).len(),
        1
    );
}
