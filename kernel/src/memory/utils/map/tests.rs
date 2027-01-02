use super::node::{node, Link, MOST};
use super::{Map, Set};
use std::boxed::Box;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::rc::Rc;
use std::vec::Vec;

type Look = Box<dyn FnMut()>;
std::thread_local!(static LOOK: RefCell<Option<Look>> = const { RefCell::new(None) });

/// Called after each write that a change makes: everything could stop there.
pub(super) fn step() {
    let look = LOOK.take();
    if let Some(mut look) = look {
        look();
        LOOK.set(Some(look));
    }
}

fn random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state >> 8
}

/// The shape: leaves at the same depth, none is empty, the keys of a node below are where its own key says.
fn check<K: Ord + Clone + std::fmt::Debug, V>(map: &Map<K, V>) {
    fn below<K: Ord + Clone + std::fmt::Debug>(link: Link<K>, from: Option<K>, to: Option<K>) {
        // SAFETY: a node of the map.
        let head = unsafe { link.as_ref() };
        assert!((1..=MOST).contains(&head.len()), "{} in a node", head.len());
        // SAFETY: less than their number.
        let keys: Vec<K> = (0..head.len()).map(|at| unsafe { head.key(at) }.clone()).collect();
        // The first key of a node with others below says nothing: all that is less than the second one goes there.
        let told = &keys[usize::from(head.height != 0)..];
        assert!(told.is_sorted_by(|a, b| a < b), "{keys:?}");
        assert!(told.iter().all(|key| from.as_ref().is_none_or(|from| from <= key) && to.as_ref().is_none_or(|to| key < to)));
        for at in 0..if head.height == 0 { 0 } else { head.len() } {
            // SAFETY: as above.
            let link_below = unsafe { *node::<K, Link<K>>(link).thing(at) };
            // SAFETY: as above.
            assert_eq!(unsafe { link_below.as_ref() }.height + 1, head.height);
            let from = if at == 0 { from.clone() } else { Some(keys[at].clone()) };
            below(link_below, from, keys.get(at + 1).cloned().or(to.clone()));
        }
    }
    if let Some(root) = map.root() {
        below(root, None, None);
    }
}

/// Makes changes, and looks at the map after each write of each of them: it is always the one from before, or from then on the one
/// from after. All that is found that way is as good as any other map: what comes later goes on from there.
fn cut_everywhere(changes: impl Iterator<Item = (u16, Option<u32>)>) -> (usize, usize) {
    let map: *mut Map<Box<[u8]>, Rc<u32>> = Box::into_raw(Box::new(Map::new()));
    let mut model: BTreeMap<Box<[u8]>, u32> = BTreeMap::new();
    let (steps, most) = (Rc::new(RefCell::new(0)), RefCell::new(0));
    for (key, value) in changes {
        let key: Box<[u8]> = key.to_be_bytes().into();
        let before = model.clone();
        let _former = match value {
            Some(value) => model.insert(key.clone(), value),
            None => model.remove(&key),
        };
        let (after, count) = (model.clone(), steps.clone());
        let mut is_changed = false;
        LOOK.set(Some(Box::new(move || {
            // SAFETY: the change does nothing while this looks, and has nothing that is not written yet.
            let map = unsafe { &*map };
            check(map);
            let now = |to: &BTreeMap<Box<[u8]>, u32>| map.iter().map(|(key, value)| (key, **value)).eq(to.iter().map(|(key, value)| (key, *value)));
            is_changed |= !now(&before);
            assert!(if is_changed { now(&after) } else { true }, "neither before nor after");
            assert_eq!(map.len(), if is_changed { after.len() } else { before.len() });
            assert!(map.iter().all(|(key, value)| map.get(key).is_some_and(|found| Rc::ptr_eq(found, value))));
            *count.borrow_mut() += 1;
        })));
        // SAFETY: only used here, and by `step`.
        unsafe {
            match value {
                Some(value) => drop((*map).insert(key, Rc::new(value))),
                None => drop((*map).remove(&key)),
            }
        }
        LOOK.set(None);
        most.replace_with(|most| (*most).max(model.len()));
        // SAFETY: as above.
        let map = unsafe { &*map };
        assert!(map.iter().map(|(key, value)| (key, **value)).eq(model.iter().map(|(key, value)| (key, *value))));
        assert!(map.values().all(|value| Rc::strong_count(value) == 1), "a value is kept, or dropped twice");
    }
    // SAFETY: made above.
    drop(unsafe { Box::from_raw(map) });
    (steps.take(), most.take())
}

#[test]
fn a_change_is_seen_whole_or_not_at_all() {
    let mut state = 0x9E37_79B9_7F4A_7C15;
    // It grows, then shrinks to nothing, and again: nodes are cut in two and brought together on all levels.
    let changes = (0..6000u32).map(move |i| {
        let (key, dice) = ((random(&mut state) % 700) as u16, random(&mut state) % 10);
        (key, (dice < if i / 1500 % 2 == 0 { 8 } else { 1 }).then_some(i))
    });
    let (steps, most) = cut_everywhere(changes);
    assert!(steps > 20_000 && most > 400, "{steps} steps, {most} at most");
}

#[test]
fn in_order_and_back() {
    let up = (0..800).map(|i| (i, Some(1)));
    let down = (0..800).map(|i| (i, None));
    cut_everywhere(up.clone().chain(down.clone()));
    cut_everywhere(up.clone().rev().chain(down.clone().rev()));
    cut_everywhere(up.chain(down.rev()));
}

/// Everything that the kernel asks of it gives what the one of the language gives.
#[test]
fn it_answers_as_the_other_one() {
    let mut state = 0xD1B5_4A32_D192_ED03;
    let (mut map, mut model) = (Map::<u64, u64>::new(), BTreeMap::new());
    for i in 0..60_000u64 {
        let key = random(&mut state) % 20_000;
        match random(&mut state) % 16 {
            0..8 => assert_eq!(map.insert(key, i), model.insert(key, i)),
            8..12 => assert_eq!(map.remove(&key), model.remove(&key)),
            12 => assert_eq!(map.get_mut(&key).map(|value| core::mem::replace(value, i)), model.get_mut(&key).map(|value| core::mem::replace(value, i))),
            13 => assert_eq!((*map.get_or_insert_with(key, || i), map.contains_key(&(key + 1))), (*model.entry(key).or_insert(i), model.contains_key(&(key + 1)))),
            14 => {
                let other = key + random(&mut state) % 90;
                let bounds = [Included(key), Excluded(key), Unbounded];
                let start = bounds[(random(&mut state) % if i % 50 == 0 { 3 } else { 2 }) as usize];
                let end = match random(&mut state) % 2 {
                    0 => Included(other),
                    _ => Excluded(other + 1),
                };
                assert!(map.range((start, end)).eq(model.range((start, end))));
                assert!(map.range((start, end)).rev().eq(model.range((start, end)).rev()));
                let (mut both, mut both_of_model) = (map.range((start, end)), model.range((start, end)));
                while both_of_model.clone().next().is_some() {
                    let turn = random(&mut state) % 2 == 0;
                    let one = if turn { (both.next(), both_of_model.next()) } else { (both.next_back(), both_of_model.next_back()) };
                    assert_eq!(one.0, one.1);
                }
                assert!(both.next().is_none() && both.next_back().is_none());
                assert!(map.range_mut((start, end)).map(|(key, value)| (*key, *value)).eq(model.range((start, end)).map(|(key, value)| (*key, *value))));
            }
            _ => assert_eq!((map.first_key_value(), map.last_key_value(), map.len()), (model.first_key_value(), model.last_key_value(), model.len())),
        }
    }
    check(&map);
    map.retain(|key, value| (key ^ *value) % 3 != 0);
    model.retain(|key, value| (key ^ *value) % 3 != 0);
    assert!(map.iter().eq(model.iter()) && map.clone() == map);
    let (after, after_of_model) = (map.split_off(&9_000), model.split_off(&9_000));
    assert!(map.iter().eq(model.iter()) && after.iter().eq(after_of_model.iter()) && map != after);
    assert_eq!((map.pop_first(), map.pop_last()), (model.pop_first(), model.pop_last()));
    assert!(after.into_iter().eq(after_of_model));
    map.clear();
    assert!(map.is_empty() && map.len() == 0 && map.iter().next().is_none() && map.range(3..5).next().is_none());
    // Nothing there, and an end before the beginning.
    map.extend([(4, 4), (9, 9)]);
    assert!(map.range(5..9).next().is_none() && map.range(8..3).next().is_none() && map.range((Excluded(4), Excluded(4))).next().is_none());
}

/// One word against a list: every place, for every number of things.
#[test]
fn an_order_is_a_list_in_a_word() {
    use super::node::Order;
    let list = |order: Order| (0..15).map(|at| order.place(at)).collect::<Vec<_>>();
    let mut state = 7;
    for round in 0..4000 {
        let len = round % 15;
        let mut order = Order::straight(0);
        for have in 0..len {
            order = order.with(random(&mut state) as usize % (have + 1), have + random(&mut state) as usize % (15 - have));
        }
        let before = list(order);
        let mut all = before.clone();
        all.sort();
        assert!(order.len() == len && all == (0..15).collect::<Vec<_>>(), "{before:?}");
        for free in len..15 {
            for at in 0..=len {
                let (with, mut expected) = (order.with(at, free), before.clone());
                let place = expected.remove(free);
                expected.insert(at, place);
                assert_eq!((with.len(), list(with)), (len + 1, expected));
            }
            for at in 0..len {
                let (replaced, mut expected) = (order.replaced(at, free), before.clone());
                expected.swap(at, free);
                assert_eq!((replaced.len(), list(replaced)), (len, expected));
            }
        }
        for at in 0..len {
            let (without, mut expected) = (order.without(at), before.clone());
            let place = expected.remove(at);
            expected.insert(len - 1, place);
            assert_eq!((without.len(), list(without)), (len - 1, expected));
        }
    }
}

#[test]
fn a_set_is_a_map() {
    let mut set: Set<(u8, u32)> = [(3, 1), (1, 2), (3, 1), (2, 9)].into_iter().collect();
    assert!(set.len() == 3 && !set.insert((1, 2)) && set.insert((1, 3)) && set.contains(&(2, 9)) && set.remove(&(2, 9)) && !set.remove(&(2, 9)));
    assert!(set.range((1, 0)..(2, 0)).eq(&[(1, 2), (1, 3)]) && (set.first(), set.last()) == (Some(&(1, 2)), Some(&(3, 1))));
    set.retain(|(first, _)| *first != 1);
    assert!(set.clone() == set && set.pop_first() == Some((3, 1)) && set.is_empty());
}
