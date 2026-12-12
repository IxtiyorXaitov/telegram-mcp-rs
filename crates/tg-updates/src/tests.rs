#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::time::{Duration, Instant};

use tl_api::{enums, types};

use super::*;

fn del(pts: i32, count: i32) -> Item {
    Item::Update(enums::Update::DeleteMessages(Box::new(
        types::UpdateDeleteMessages {
            messages: vec![pts],
            pts,
            pts_count: count,
        },
    )))
}

fn chan_msg(channel_id: i64, pts: i32) -> Item {
    Item::Update(enums::Update::NewChannelMessage(Box::new(
        types::UpdateNewChannelMessage {
            message: enums::Message::Empty(Box::new(types::MessageEmpty {
                id: pts,
                peer_id: Some(enums::Peer::Channel(Box::new(types::PeerChannel {
                    channel_id,
                }))),
            })),
            pts,
            pts_count: 1,
        },
    )))
}

fn read_inbox(channel_id: i64, pts: i32) -> Item {
    Item::Update(enums::Update::ReadChannelInbox(Box::new(
        types::UpdateReadChannelInbox {
            folder_id: None,
            channel_id,
            max_id: 1,
            still_unread_count: 0,
            pts,
        },
    )))
}

fn combined(updates: Vec<Item>) -> Combined {
    Combined {
        updates,
        users: Vec::new(),
        chats: Vec::new(),
        date: Some(100),
        seq_start: 0,
        seq: 0,
        self_outgoing: false,
    }
}

fn pts_of(b: &Batch) -> Vec<i32> {
    b.updates
        .iter()
        .map(|u| PtsInfo::of(u).map_or(0, |p| p.pts))
        .collect()
}

fn boxed(state: UpdateState) -> MessageBox {
    let mut mb = MessageBox::new();
    mb.load(state, &[], Instant::now());
    mb
}

#[test]
fn in_order_duplicates_and_sorting() {
    let now = Instant::now();
    let mut mb = boxed(UpdateState {
        pts: 10,
        qts: 0,
        date: 1,
        seq: 0,
    });
    let b = mb
        .process_updates(combined(vec![del(12, 1), del(11, 1)]), now)
        .unwrap();
    assert_eq!(pts_of(&b), [11, 12]);
    let b = mb.process_updates(combined(vec![del(12, 1)]), now).unwrap();
    assert_eq!(b.updates, [] as [adapt::Item; 0]);
    assert_eq!(
        mb.session_state().0,
        UpdateState {
            pts: 12,
            qts: 0,
            date: 100,
            seq: 0
        }
    );
}

#[test]
fn gaps_wait_then_ask_for_difference() {
    let now = Instant::now();
    let mut mb = boxed(UpdateState {
        pts: 10,
        qts: 0,
        date: 1,
        seq: 0,
    });
    let b = mb.process_updates(combined(vec![del(13, 1)]), now).unwrap();
    assert_eq!(b.updates, [] as [adapt::Item; 0]);
    assert_eq!(mb.check_deadlines(now), now + POSSIBLE_GAP_TIMEOUT);
    assert!(mb.get_difference().is_none());
    // The missing updates arrive in time: everything is applied in order.
    let b = mb
        .process_updates(combined(vec![del(11, 1), del(12, 1)]), now)
        .unwrap();
    assert_eq!(pts_of(&b), [11, 12, 13]);

    // This time they don't.
    mb.process_updates(combined(vec![del(20, 1)]), now).unwrap();
    let later = now + POSSIBLE_GAP_TIMEOUT;
    mb.check_deadlines(later);
    let req = mb.get_difference().unwrap();
    assert_eq!((req.pts, req.date, req.qts), (13, 100, 0));
}

#[test]
fn seq_rules() {
    let now = Instant::now();
    let mut mb = boxed(UpdateState {
        pts: 1,
        qts: 0,
        date: 1,
        seq: 5,
    });
    let mut c = combined(vec![del(2, 1)]);
    c.seq_start = 5;
    c.seq = 5;
    assert_eq!(
        mb.process_updates(c, now).unwrap().updates,
        [] as [adapt::Item; 0]
    );
    let mut c = combined(vec![del(2, 1)]);
    c.seq_start = 6;
    c.seq = 6;
    assert_eq!(pts_of(&mb.process_updates(c, now).unwrap()), [2]);
    assert_eq!(mb.session_state().0.seq, 6);
    let mut c = combined(vec![del(3, 1)]);
    c.seq_start = 8;
    c.seq = 8;
    assert_eq!(mb.process_updates(c, now).unwrap_err(), Gap);
    assert!(mb.get_difference().is_some());
}

#[test]
fn too_long_and_self_outgoing() {
    let now = Instant::now();
    let mut mb = boxed(UpdateState {
        pts: 1,
        qts: 0,
        date: 1,
        seq: 0,
    });
    let c = adapt(enums::Updates::TooLong, false);
    assert_eq!(mb.process_updates(c, now).unwrap_err(), Gap);
    mb.end_difference(now);
    let b = mb.process_updates(affected(5, 4), now).unwrap();
    assert_eq!(b.updates, [] as [adapt::Item; 0]);
    assert_eq!(mb.session_state().0.pts, 5);
    // Affected results do not move the date.
    assert_eq!(mb.session_state().0.date, 1);
}

#[test]
fn channels_seed_on_first_sight() {
    let now = Instant::now();
    let mut mb = boxed(UpdateState {
        pts: 1,
        qts: 0,
        date: 1,
        seq: 0,
    });
    let b = mb
        .process_updates(combined(vec![read_inbox(77, 1), chan_msg(77, 2)]), now)
        .unwrap();
    assert_eq!(b.updates.len(), 2);
    assert_eq!(mb.session_state().1, [(77, 2)]);
    // A gap in the channel only affects the channel.
    mb.process_updates(combined(vec![chan_msg(77, 5)]), now)
        .unwrap();
    mb.check_deadlines(now + POSSIBLE_GAP_TIMEOUT);
    assert!(mb.get_difference().is_none());
    assert!(mb.get_channel_difference(|_| None, false, now).is_none());
    // Unknown access hash: the channel was forgotten.
    assert_eq!(mb.session_state().1, [] as [(i64, i32); 0]);
}

#[test]
fn channel_difference_round_trip() {
    let now = Instant::now();
    let mut mb = MessageBox::new();
    mb.load(
        UpdateState {
            pts: 1,
            qts: 0,
            date: 1,
            seq: 0,
        },
        &[(5, 10)],
        now,
    );
    mb.try_begin_get_diff(Entry::Channel(5));
    let (id, req) = mb
        .get_channel_difference(|id| Some(id * 100), false, now)
        .unwrap();
    assert_eq!((id, req.pts, req.limit), (5, 10, USER_CHANNEL_DIFF_LIMIT));
    let diff = enums::updates::ChannelDifference::ChannelDifference(Box::new(
        types::updates::ChannelDifference {
            r#final: true,
            pts: 12,
            timeout: None,
            topics: None,
            new_messages: vec![enums::Message::Empty(Box::new(types::MessageEmpty {
                id: 1,
                peer_id: None,
            }))],
            other_updates: vec![match chan_msg(5, 12) {
                Item::Update(u) => u,
                _ => unreachable!(),
            }],
            chats: Vec::new(),
            users: Vec::new(),
        },
    ));
    let b = mb.apply_channel_difference(5, diff, now);
    // The edit-like update inside the difference is passed through, then the new message.
    assert_eq!(b.updates.len(), 2);
    assert_eq!(mb.session_state().1, [(5, 12)]);
    assert!(mb.get_channel_difference(Some, false, now).is_none());
}

#[test]
fn account_difference() {
    let now = Instant::now();
    let mut mb = boxed(UpdateState {
        pts: 10,
        qts: 3,
        date: 50,
        seq: 0,
    });
    mb.try_begin_get_diff(Entry::Account);
    let req = mb.get_difference().unwrap();
    assert_eq!((req.pts, req.qts, req.date), (10, 3, 50));
    let state = enums::updates::State::State(Box::new(types::updates::State {
        pts: 15,
        qts: 3,
        date: 60,
        seq: 2,
        unread_count: 0,
    }));
    let slice = enums::updates::Difference::Slice(Box::new(types::updates::DifferenceSlice {
        topics: None,
        new_messages: Vec::new(),
        new_encrypted_messages: Vec::new(),
        other_updates: vec![match del(12, 2) {
            Item::Update(u) => u,
            _ => unreachable!(),
        }],
        chats: Vec::new(),
        users: Vec::new(),
        intermediate_state: state,
    }));
    let b = mb.apply_difference(slice, now);
    assert_eq!(b.updates.len(), 1);
    assert_eq!(
        mb.session_state().0,
        UpdateState {
            pts: 15,
            qts: 3,
            date: 60,
            seq: 2
        }
    );
    // A slice keeps the difference going.
    assert_eq!(mb.get_difference().unwrap().pts, 15);
    let empty = enums::updates::Difference::Empty(Box::new(types::updates::DifferenceEmpty {
        date: 70,
        seq: 3,
    }));
    mb.apply_difference(empty, now);
    assert!(mb.get_difference().is_none());
    assert_eq!(mb.session_state().0.date, 70);
}

#[test]
fn idle_entries_are_checked() {
    let now = Instant::now();
    let mut mb = boxed(UpdateState {
        pts: 10,
        qts: 0,
        date: 1,
        seq: 0,
    });
    assert_eq!(mb.check_deadlines(now), now + NO_UPDATES_TIMEOUT);
    mb.check_deadlines(now + NO_UPDATES_TIMEOUT + Duration::from_secs(1));
    assert!(mb.get_difference().is_some());
}

#[test]
fn own_answers_release_server_updates() {
    let now = Instant::now();
    let mut mb = boxed(UpdateState {
        pts: 10,
        qts: 0,
        date: 1,
        seq: 0,
    });
    // The server's update overtakes the answer to our own request.
    let held = mb.process_updates(combined(vec![del(12, 1)]), now).unwrap();
    assert_eq!(held.updates.len(), 0);
    let b = mb.process_updates(affected(11, 1), now).unwrap();
    assert_eq!(pts_of(&b), [12]);
    assert_eq!(mb.session_state().0.pts, 12);
}
