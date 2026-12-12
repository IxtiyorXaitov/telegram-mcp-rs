#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::unused_async_trait_impl
)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tg_updates::{Item, PtsInfo};
use tl_api::runtime::Serializable;
use tl_api::types;

use super::*;

#[derive(Default)]
struct Script {
    states: VecDeque<enums::updates::State>,
    diffs: VecDeque<enums::updates::Difference>,
    diff_reqs: Vec<functions::updates::GetDifference>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Script>>);

impl DiffSource for Fake {
    async fn get_state(&self) -> Result<enums::updates::State, Error> {
        Ok(self.0.lock().unwrap().states.pop_front().unwrap())
    }
    async fn get_difference(
        &self,
        req: functions::updates::GetDifference,
    ) -> Result<enums::updates::Difference, Error> {
        let mut s = self.0.lock().unwrap();
        s.diff_reqs.push(req);
        Ok(s.diffs.pop_front().unwrap())
    }
    async fn get_channel_difference(
        &self,
        _: functions::updates::GetChannelDifference,
    ) -> Result<enums::updates::ChannelDifference, Error> {
        Err(Error::Dropped)
    }
}

type Saved = Option<(UpdateState, Vec<(i64, i32)>)>;

#[derive(Clone, Default)]
struct Host(Arc<Mutex<Saved>>);

impl UpdateHost for Host {
    fn load_state(&self) -> Option<(UpdateState, Vec<(i64, i32)>)> {
        self.0.lock().unwrap().clone()
    }
    async fn save_state(&self, state: UpdateState, channels: Vec<(i64, i32)>) {
        *self.0.lock().unwrap() = Some((state, channels));
    }
    fn channel_hash(&self, _: i64) -> Option<i64> {
        None
    }
    fn absorb(&self, _: &[enums::User], _: &[enums::Chat]) {}
}

fn state(pts: i32) -> enums::updates::State {
    enums::updates::State::State(Box::new(types::updates::State {
        pts,
        qts: 0,
        date: 1,
        seq: 0,
        unread_count: 0,
    }))
}

fn del(pts: i32) -> enums::Update {
    enums::Update::DeleteMessages(Box::new(types::UpdateDeleteMessages {
        messages: vec![pts],
        pts,
        pts_count: 1,
    }))
}

fn short(update: enums::Update) -> Incoming {
    let u = enums::Updates::UpdateShort(Box::new(types::UpdateShort { update, date: 5 }));
    Incoming::Updates(u.to_bytes())
}

fn pts(b: &Batch) -> Vec<i32> {
    b.updates
        .iter()
        .map(|u| PtsInfo::of(u).map_or(0, |p| p.pts))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn orders_updates_and_fills_gaps_with_a_difference() {
    let fake = Fake::default();
    fake.0.lock().unwrap().states.push_back(state(10));
    fake.0
        .lock()
        .unwrap()
        .diffs
        .push_back(enums::updates::Difference::Difference(Box::new(
            types::updates::Difference {
                topics: None,
                new_messages: Vec::new(),
                new_encrypted_messages: Vec::new(),
                other_updates: vec![del(12)],
                chats: Vec::new(),
                users: Vec::new(),
                state: state(13),
            },
        )));
    let host = Host::default();
    let (tx, rx) = mpsc::channel(8);
    let (mut out, _own, _task) = spawn(fake.clone(), host.clone(), rx, RunnerConfig::default());

    tx.send(short(del(11))).await.unwrap();
    assert_eq!(pts(&out.recv().await.unwrap()), [11]);

    // 12 is missing: 13 waits, then the difference brings 12 and the state moves to 13.
    tx.send(short(del(13))).await.unwrap();
    let b = tokio::time::timeout(Duration::from_secs(5), out.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pts(&b), [12]);
    assert_eq!(fake.0.lock().unwrap().diff_reqs[0].pts, 11);
    assert_eq!(host.0.lock().unwrap().as_ref().unwrap().0.pts, 13);

    tx.send(short(del(14))).await.unwrap();
    let b = out.recv().await.unwrap();
    assert!(matches!(&b.updates[0], Item::Update(_)));
    assert_eq!(pts(&b), [14]);
}

#[tokio::test(start_paused = true)]
async fn catches_up_from_saved_state() {
    let fake = Fake::default();
    fake.0
        .lock()
        .unwrap()
        .diffs
        .push_back(enums::updates::Difference::Empty(Box::new(
            types::updates::DifferenceEmpty { date: 9, seq: 0 },
        )));
    let host = Host::default();
    *host.0.lock().unwrap() = Some((
        UpdateState {
            pts: 50,
            qts: 0,
            date: 3,
            seq: 0,
        },
        Vec::new(),
    ));
    let (tx, rx) = mpsc::channel(8);
    let (mut out, own, _task) = spawn(fake.clone(), host.clone(), rx, RunnerConfig::default());

    // Our own request moved pts: tracked, not dispatched.
    own.feed(enums::Updates::UpdateShort(Box::new(types::UpdateShort {
        update: del(51),
        date: 9,
    })));
    tx.send(short(del(52))).await.unwrap();
    assert_eq!(pts(&out.recv().await.unwrap()), [52]);
    assert_eq!(fake.0.lock().unwrap().diff_reqs[0].pts, 50);
}
