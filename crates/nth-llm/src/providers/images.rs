//! What a request's images become before it goes out: text where the
//! model cannot see them or one is too large, and fewer of them where
//! there are too many. The history is never changed, only the request
//! built from it.

use nth_protocol::{
    IMAGE_REMOVED, Image, MAX_IMAGE_BYTES, Message, image_too_large, image_unsupported,
};

/// Past either, the oldest images go: what one request may carry before
/// some endpoints time out or refuse it (52 MiB failed in testing, 26 MiB
/// passed everywhere), and the count past which models were seen to lose
/// track of them.
const TRIGGER_BYTES: usize = 25 * 1024 * 1024;
const MAX_IMAGES: usize = 50;
/// Down to these, so the next few images do not move the cut again: each
/// move changes the start of the request and so loses the prompt cache.
const TARGET_BYTES: usize = 15 * 1024 * 1024;
const TARGET_IMAGES: usize = 40;

/// The messages to send in place of `messages`, or `None` when they carry
/// no image and go as they are. `takes_images` is what the catalogue says
/// of the model; a model it does not know is sent its images.
pub(super) fn prepare(messages: &[Message], takes_images: Option<bool>) -> Option<Vec<Message>> {
    let any = messages
        .iter()
        .any(|m| matches!(m, Message::ToolResult { images, .. } if !images.is_empty()));
    if !any {
        return None;
    }
    let mut messages = messages.to_vec();
    replace(&mut messages, |image| match (&image.data, takes_images) {
        // Its file was gone when the session loaded.
        (None, _) => Some(IMAGE_REMOVED.to_string()),
        (Some(_), Some(false)) => Some(image_unsupported(&image.path.display().to_string())),
        (Some(data), _) if data.len() * 3 / 4 > MAX_IMAGE_BYTES => {
            Some(image_too_large(&image.path.display().to_string()))
        }
        _ => None,
    });
    bound(&mut messages);
    Some(messages)
}

/// Replaces the oldest images with the removal note. The cut is where
/// replaying the history oldest first puts it: whenever the images kept
/// pass `TRIGGER_BYTES` or `MAX_IMAGES`, the oldest go down to
/// `TARGET_BYTES` and `TARGET_IMAGES`. So a new image moves it only once
/// those since the cut pass a bound again, by many at once, and the
/// requests between start the same, which keeps the provider's prompt
/// cache. A run of tool results is what the model asked to see in one
/// step, so the replay never cuts into the run of the image that passed
/// the bound while that run is the latest: a run too large alone loses its
/// oldest at the reply that ends it, and the latest run, ended by none,
/// loses its largest first, until it is within. Each prefix of the history
/// thus replays to the same cut whatever follows it.
fn bound(messages: &mut [Message]) {
    let mut sizes = Vec::new();
    let mut kept = Kept::default();
    // Where the images of the run under way start.
    let mut latest = 0;
    for message in messages.iter() {
        match message {
            Message::Assistant(_) => {
                if !kept.within() {
                    kept.trim(&sizes, sizes.len());
                }
                latest = sizes.len();
            }
            Message::ToolResult { images, .. } => {
                for image in images {
                    sizes.push(size(image));
                    kept.bytes += size(image);
                    kept.count += 1;
                    if !kept.within() {
                        kept.trim(&sizes, latest);
                    }
                }
            }
            _ => {}
        }
    }
    let mut gone = vec![false; sizes.len() - latest];
    if !kept.within() {
        let mut largest: Vec<(usize, usize)> =
            sizes[latest..].iter().copied().enumerate().collect();
        // Stable, so of two the same size the older goes first.
        largest.sort_by_key(|&(_, size)| std::cmp::Reverse(size));
        for (at, size) in largest {
            if kept.within() {
                break;
            }
            gone[at] = true;
            kept.bytes -= size;
            kept.count -= 1;
        }
    }
    let cut = kept.cut;
    let mut at = 0;
    replace(messages, |_| {
        at += 1;
        let at = at - 1;
        (at < cut || (at >= latest && gone[at - latest])).then(|| IMAGE_REMOVED.to_string())
    });
}

/// The images the replay keeps: those from `cut` on, of `bytes` in all.
#[derive(Default)]
struct Kept {
    cut: usize,
    bytes: usize,
    count: usize,
}

impl Kept {
    fn within(&self) -> bool {
        self.bytes <= TRIGGER_BYTES && self.count <= MAX_IMAGES
    }

    /// Drops the oldest down to the targets, never `floor` or past it.
    fn trim(&mut self, sizes: &[usize], floor: usize) {
        while (self.bytes > TARGET_BYTES || self.count > TARGET_IMAGES) && self.cut < floor {
            self.bytes -= sizes[self.cut];
            self.count -= 1;
            self.cut += 1;
        }
    }
}

fn size(image: &Image) -> usize {
    image.data.as_deref().map_or(0, str::len)
}

/// Goes through the images oldest first; each `text` returns is put in the
/// result's text in the image's place, and the image is dropped.
fn replace(messages: &mut [Message], mut text: impl FnMut(&Image) -> Option<String>) {
    for message in messages {
        let Message::ToolResult {
            content, images, ..
        } = message
        else {
            continue;
        };
        images.retain(|image| match text(image) {
            Some(note) => {
                content.push_str("\n\n");
                content.push_str(&note);
                false
            }
            None => true,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(name: &str, bytes: usize) -> Image {
        Image {
            mime: "image/png".into(),
            sha256: name.into(),
            width: 1,
            height: 1,
            path: format!("/images/{name}.png").into(),
            data: Some("A".repeat(bytes).into()),
        }
    }

    fn result(images: Vec<Image>) -> Message {
        Message::ToolResult {
            call_id: "1".into(),
            content: "Image read".into(),
            images,
            is_error: false,
        }
    }

    fn images(messages: &[Message]) -> impl Iterator<Item = &Image> {
        messages.iter().flat_map(|m| match m {
            Message::ToolResult { images, .. } => images.as_slice(),
            _ => &[],
        })
    }

    fn kept(messages: &[Message]) -> Vec<String> {
        images(messages).map(|i| i.sha256.clone()).collect()
    }

    #[test]
    fn a_request_without_images_goes_as_it_is() {
        let messages = [Message::User("hi".into()), result(Vec::new())];
        assert_eq!(prepare(&messages, Some(false)), None);
    }

    #[test]
    fn a_model_that_takes_no_images_is_told_so() {
        let messages = prepare(&[result(vec![image("a", 4)])], Some(false)).expect("rewritten");
        assert_eq!(
            messages,
            [Message::tool_result(
                "1",
                format!("Image read\n\n{}", image_unsupported("/images/a.png"))
            )]
        );
    }

    #[test]
    fn a_model_that_takes_them_or_is_unknown_gets_them() {
        for takes in [Some(true), None] {
            let messages = prepare(&[result(vec![image("a", 4)])], takes).expect("rewritten");
            assert_eq!(kept(&messages), ["a"], "{takes:?}");
        }
    }

    #[test]
    fn an_image_whose_file_was_gone_becomes_the_note() {
        let mut gone = image("a", 4);
        gone.data = None;
        let messages = prepare(&[result(vec![gone])], Some(true)).expect("rewritten");
        let Message::ToolResult {
            content, images, ..
        } = &messages[0]
        else {
            panic!("a tool result");
        };
        assert_eq!(content, &format!("Image read\n\n{IMAGE_REMOVED}"));
        assert!(images.is_empty());
    }

    #[test]
    fn an_image_over_the_cap_becomes_the_note() {
        let bytes = MAX_IMAGE_BYTES * 4 / 3 + 4;
        let messages = prepare(&[result(vec![image("a", bytes)])], Some(true)).expect("rewritten");
        let Message::ToolResult {
            content, images, ..
        } = &messages[0]
        else {
            panic!("a tool result");
        };
        assert_eq!(
            content,
            &format!("Image read\n\n{}", image_too_large("/images/a.png"))
        );
        assert!(images.is_empty());
    }

    fn assistant() -> Message {
        Message::Assistant(Default::default())
    }

    fn named(prefix: &str, count: usize, bytes: usize) -> Vec<Image> {
        (0..count)
            .map(|i| image(&format!("{prefix}{i}"), bytes))
            .collect()
    }

    const MIB: usize = 1024 * 1024;

    #[test]
    fn too_many_bytes_drop_the_oldest_down_to_the_target() {
        let messages = [
            result(named("old", 6, 3 * MIB)),
            assistant(),
            result(named("new", 3, 3 * MIB)),
        ];
        let messages = prepare(&messages, Some(true)).expect("rewritten");
        assert_eq!(
            kept(&messages),
            ["old4", "old5", "new0", "new1", "new2"],
            "27 MiB down to 15"
        );
    }

    #[test]
    fn the_latest_run_survives_what_came_before() {
        let messages = [
            result(named("old", 4, 2560 * 1024)),
            assistant(),
            result(named("new", 6, 3 * MIB)),
        ];
        let messages = prepare(&messages, Some(true)).expect("rewritten");
        assert_eq!(
            kept(&messages),
            ["new0", "new1", "new2", "new3", "new4", "new5"],
            "the old 10 MiB go, the new 18 MiB stay though past the target"
        );
    }

    #[test]
    fn a_latest_run_too_large_alone_loses_its_largest() {
        let mut new = named("big", 9, 3 * MIB);
        new.insert(4, image("small", MIB));
        let messages = [result(named("old", 1, MIB)), assistant(), result(new)];
        let messages = prepare(&messages, Some(true)).expect("rewritten");
        assert_eq!(
            kept(&messages),
            [
                "big1", "big2", "big3", "small", "big4", "big5", "big6", "big7", "big8"
            ],
            "the old one, then the oldest of the largest: 25 MiB left"
        );
    }

    /// A history of `count` 3 MiB images, each read in its own step.
    fn steps(count: usize) -> Vec<Message> {
        (0..count)
            .flat_map(|i| [result(vec![image(&i.to_string(), 3 * MIB)]), assistant()])
            .collect()
    }

    #[test]
    fn a_new_image_moves_the_cut_only_past_the_trigger() {
        // 27 MiB: the oldest four go, down to 15.
        let before = prepare(&steps(9), Some(true)).expect("rewritten");
        assert_eq!(kept(&before), ["4", "5", "6", "7", "8"]);
        // 30 MiB in all, yet only 18 since the cut: the same four go, so
        // the request starts as the last one did and its cache holds.
        let after = prepare(&steps(10), Some(true)).expect("rewritten");
        assert_eq!(after[..before.len()], before[..]);
        assert_eq!(kept(&after), ["4", "5", "6", "7", "8", "9"]);
        // Past the trigger again (27 MiB since the cut), it moves at once
        // by several, down to the target.
        let later = prepare(&steps(13), Some(true)).expect("rewritten");
        assert_eq!(kept(&later), ["8", "9", "10", "11", "12"]);
    }

    #[test]
    fn a_cut_held_back_by_the_latest_run_stays_once_that_run_is_older() {
        // The run that crosses 25 MiB is the last message: the two before
        // it go, and it stays whole at 21 MiB though past the target.
        let mut history = steps(2);
        history.push(result(named("n", 7, 3 * MIB)));
        let before = prepare(&history, Some(true)).expect("rewritten");
        assert_eq!(kept(&before), ["n0", "n1", "n2", "n3", "n4", "n5", "n6"]);
        // The model answers and reads one more: that run is older now, yet
        // the cut stays where it was, under the 25 MiB.
        history.extend([assistant(), result(vec![image("x", 3 * MIB)])]);
        let after = prepare(&history, Some(true)).expect("rewritten");
        assert_eq!(after[..before.len()], before[..]);
        assert_eq!(kept(&after).len(), 8);
        // Past it again, the cut moves into the older run.
        history.extend([assistant(), result(vec![image("y", 3 * MIB)])]);
        let later = prepare(&history, Some(true)).expect("rewritten");
        assert_eq!(kept(&later), ["n4", "n5", "n6", "x", "y"]);
    }

    #[test]
    fn an_older_run_trimmed_alone_keeps_its_cut_when_images_follow() {
        let mut history = vec![
            result(named("big", 10, 3 * MIB)),
            assistant(),
            Message::User("go on".into()),
        ];
        let before = prepare(&history, Some(true)).expect("rewritten");
        assert_eq!(kept(&before), ["big5", "big6", "big7", "big8", "big9"]);
        history.extend([assistant(), result(vec![image("x", 2 * MIB)])]);
        let after = prepare(&history, Some(true)).expect("rewritten");
        assert_eq!(after[..before.len()], before[..]);
        assert_eq!(kept(&after), ["big5", "big6", "big7", "big8", "big9", "x"]);
    }

    #[test]
    fn an_older_run_of_too_many_keeps_its_cut_when_images_follow() {
        let mut history = vec![
            result(named("t", 60, 1)),
            assistant(),
            Message::User("go on".into()),
        ];
        let before = prepare(&history, Some(true)).expect("rewritten");
        assert_eq!(kept(&before).len(), TARGET_IMAGES);
        assert_eq!(kept(&before)[0], "t20");
        history.extend([assistant(), result(vec![image("x", 1)])]);
        let after = prepare(&history, Some(true)).expect("rewritten");
        assert_eq!(after[..before.len()], before[..]);
        assert_eq!(kept(&after).len(), TARGET_IMAGES + 1);
    }

    #[test]
    fn an_older_run_too_large_alone_loses_its_oldest() {
        let messages = [
            result(named("big", 10, 3 * MIB)),
            assistant(),
            Message::User("go on".into()),
        ];
        let messages = prepare(&messages, Some(true)).expect("rewritten");
        assert_eq!(kept(&messages), ["big5", "big6", "big7", "big8", "big9"]);
    }

    #[test]
    fn a_new_image_moves_the_count_cut_only_in_steps() {
        let tiny = |count: usize| -> Vec<Message> {
            (0..count)
                .flat_map(|i| [result(vec![image(&i.to_string(), 1)]), assistant()])
                .collect()
        };
        let before = prepare(&tiny(MAX_IMAGES + 1), Some(true)).expect("rewritten");
        let after = prepare(&tiny(MAX_IMAGES + 2), Some(true)).expect("rewritten");
        assert_eq!(after[..before.len()], before[..]);
        assert_eq!(kept(&after).len(), TARGET_IMAGES + 1);
    }

    #[test]
    fn too_many_images_drop_the_oldest() {
        let messages = [
            result(named("old", 2, 1)),
            assistant(),
            result(named("new", MAX_IMAGES, 1)),
        ];
        let messages = prepare(&messages, Some(true)).expect("rewritten");
        let kept = kept(&messages);
        assert_eq!(kept.len(), MAX_IMAGES);
        assert_eq!(kept[0], "new0", "the two old ones went");
    }

    #[test]
    fn too_many_images_in_the_latest_run_drop_its_oldest() {
        let messages =
            prepare(&[result(named("", MAX_IMAGES + 2, 1))], Some(true)).expect("rewritten");
        let kept = kept(&messages);
        assert_eq!(kept.len(), MAX_IMAGES);
        assert_eq!(kept[0], "2", "the two oldest went");
    }

    #[test]
    fn within_both_bounds_nothing_goes() {
        let messages = prepare(&[result(named("", MAX_IMAGES, 1))], Some(true)).expect("rewritten");
        assert_eq!(kept(&messages).len(), MAX_IMAGES);
    }
}
