//! The clip a key was pressed for is the clip that is pasted, copied, starred or deleted, whatever
//! arrives, leaves or is still being looked for at that moment.

use rune::Tx;

use super::*;
use crate::model::FilterTab;

fn delete_keys() -> Mods {
    Mods {
        cmd: true,
        shift: true,
        ..Mods::default()
    }
}

impl Rig {
    /// Does all of this before an answer of the worker can be taken in.
    fn at_once(&mut self, act: impl FnOnce(&mut ShelfState, &mut Tx) + 'static) {
        self.rt.update(act);
    }

    /// Opens the shelf and presses `keys` at once.
    fn open_and_press(&mut self, keys: impl IntoIterator<Item = (Key, Mods)>) {
        self.other.clock.advance(1_000);
        let keys: Vec<_> = keys.into_iter().collect();
        self.at_once(move |s, tx| {
            s.toggle_shelf(None, tx);
            s.handle_focus_change(true, tx);
            for (key, mods) in keys {
                s.handle_key_capture(&KeyEvent { key, mods }, tx);
            }
        });
    }
}

#[test]
fn copy_star_delete_and_the_menu_wait_for_the_search_that_was_typed() {
    // No frame between the typing and the key, so there was hardly time for an answer.
    let typed = |drawn_menus: bool| {
        let (other, ids) = abc();
        let mut rig = other.start_with(drawn_menus);
        rig.toggle();
        rig.settle();
        rig.type_text("bravo");
        (rig, ids)
    };

    let (mut rig, _) = typed(false);
    rig.command('c');
    rig.settle();
    assert_eq!(rig.clipboard_text(), "bravo");

    let (mut rig, [_, bravo, charlie]) = typed(false);
    rig.command('s');
    rig.settle();
    assert!(!rig.other.item(charlie).is_saved, "nobody chose charlie");
    assert!(rig.other.item(bravo).is_saved);

    let (mut rig, [_, bravo, charlie]) = typed(false);
    rig.key(Key::Backspace, delete_keys());
    rig.settle();
    assert!(rig.other.is_listed(charlie), "nobody chose charlie");
    assert!(!rig.other.is_listed(bravo));

    let (mut rig, [_, bravo, _]) = typed(true);
    rig.key(Key::ContextMenu, Mods::default());
    rig.settle();
    let menu = rig.rt.state.menu.as_ref().expect("the menu opens");
    assert_eq!(menu.id, bravo);
}

#[test]
fn a_filter_just_changed_is_waited_for_too() {
    let mut other = Elsewhere::new();
    let link = other.copy_text("https://example.com/kept");
    let words = other.copy_text("only words");
    let mut rig = other.open_shelf();
    rig.at_once(move |s, tx| {
        s.dispatch_filter(crate::filters::FilterEvent::SetKind(FilterTab::Links), tx);
        let (key, mods) = (Key::Backspace, delete_keys());
        s.handle_key_capture(&KeyEvent { key, mods }, tx);
    });
    rig.settle();
    assert!(rig.other.is_listed(words), "it was not under this filter");
    assert!(!rig.other.is_listed(link));
}

#[test]
fn a_chosen_clip_that_is_gone_by_the_time_of_the_answer_is_not_replaced_by_another() {
    let (other, [_, bravo, _]) = abc();
    let mut rig = other.start();
    let clock = rig.other.clock.clone();
    // Deleted by an agent. The strip has not heard yet.
    rig.other.store.hide_item(bravo, clock.as_ref()).unwrap();
    rig.open_and_press([(Key::Right, Mods::default()), (Key::Enter, Mods::default())]);
    rig.settle();
    assert_eq!(rig.clipboard_text(), "", "nobody chose another clip");
    assert_eq!(
        rig.rt.state.notice,
        Some(Notice::NotDone(Purpose::Paste, WhyNot::Deleted))
    );

    // The same without a key waiting: Return a moment later must not find another clip selected.
    let (other, [_, bravo, _]) = abc();
    let mut rig = other.start();
    let clock = rig.other.clock.clone();
    rig.other.store.hide_item(bravo, clock.as_ref()).unwrap();
    rig.announce_change();
    rig.settle();
    rig.open_and_press([(Key::Right, Mods::default())]);
    rig.settle();
    // After the store mutation arrives while closed, `bravo` is no longer in the list at all.
    assert!(!rig.order().contains(&bravo));
}

#[test]
fn a_number_pastes_the_card_that_was_in_that_place_when_it_was_pressed() {
    let (other, _) = abc();
    let mut rig = other.start();
    rig.other.copy_text("delta");
    // Shelf has not seen delta: charlie, bravo and alpha are on screen.
    rig.open_and_press([(Key::Command('2'), command())]);
    rig.settle();
    assert_eq!(rig.clipboard_text(), "bravo");
}

#[test]
fn a_number_after_typing_counts_in_the_answer() {
    let mut other = Elsewhere::new();
    for text in ["apple one", "pear", "apple two", "plum"] {
        other.copy_text(text);
    }
    let mut rig = other.open_shelf();
    rig.type_text("apple");
    rig.command('2');
    rig.settle();
    assert_eq!(rig.clipboard_text(), "apple one");
}

#[test]
fn deleting_and_starring_right_after_opening_act_on_the_card_with_the_ring() {
    let (other, [_, _, charlie]) = abc();
    let mut rig = other.start();
    let delta = rig.other.copy_text("delta");
    rig.open_and_press([
        (Key::Command('s'), command()),
        (Key::Backspace, delete_keys()),
    ]);
    rig.settle();
    assert!(!rig.other.item(delta).is_saved);
    assert!(rig.other.is_listed(delta), "delta was not on screen");
    assert!(!rig.other.is_listed(charlie));
}

#[test]
fn return_pastes_the_card_with_the_ring_once_there_was_time_to_see_it() {
    let (other, _) = abc();
    let mut rig = other.start();
    rig.other.copy_text("just now");
    // The worker is slow to answer, and charlie has had the ring for a second.
    let clock = rig.other.clock.clone();
    rig.at_once(move |s, tx| {
        s.toggle_shelf(None, tx);
        clock.advance(1_000);
        let (key, mods) = (Key::Enter, Mods::default());
        s.handle_key_capture(&KeyEvent { key, mods }, tx);
    });
    rig.settle();
    assert_eq!(rig.clipboard_text(), "charlie");
}

#[test]
fn a_second_choice_made_while_the_first_loads_is_the_one_pasted() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.key(Key::Enter, Mods::default());
    rig.key(Key::Right, Mods::default());
    rig.key(Key::Enter, Mods::default());
    rig.settle();
    assert_eq!(rig.clipboard_text(), "bravo");
}

#[test]
fn a_delete_still_waiting_for_its_search_can_be_taken_back() {
    let (other, [alpha, bravo, charlie]) = abc();
    let mut rig = other.open_shelf();
    // No answer can come in between, so the delete is still waiting at the undo.
    rig.at_once(move |s, tx| {
        s.search_edit = rune::TextEdit::new("bravo");
        for (key, mods) in [
            (Key::Backspace, delete_keys()),
            (Key::Command('z'), command()),
        ] {
            s.handle_key_capture(&KeyEvent { key, mods }, tx);
        }
    });
    rig.settle();
    assert_eq!(rig.order(), [bravo], "the search was answered");
    assert!(
        [alpha, bravo, charlie]
            .iter()
            .all(|id| rig.other.is_listed(*id))
    );
}

#[test]
fn closing_with_a_drawn_menu_open_leaves_the_next_one_able_to_open() {
    let (other, [_, bravo, charlie]) = abc();
    let mut rig = other.start_with(true);
    rig.toggle();
    rig.settle();
    rig.right_click(bravo);
    rig.turn();
    assert!(rig.rt.find("card-menu").is_some());
    rig.toggle();
    rig.settle();
    rig.toggle();
    rig.settle();
    rig.right_click(charlie);
    rig.turn();
    assert!(rig.rt.find("card-menu").is_some(), "nothing opened");
    assert_eq!(rig.rt.state.menu.as_ref().unwrap().id, charlie);
}

#[test]
fn keys_are_never_pressed_while_shelf_still_has_the_keyboard() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.press(Key::Enter);
    rig.until("the clip is on the clipboard", |r| {
        r.clipboard_text() == "charlie"
    });
    // The window never reports that it lost the keyboard.
    for _ in 0..20 {
        rig.pass(20);
        rig.settle();
    }
    assert_eq!(rig.desk.paste_count(), 0, "Shelf would have got them");
    assert!(rig.says_paste_yourself());
}

#[test]
fn moving_on_before_the_last_clip_has_loaded_ends_the_way_there() {
    let mut other = Elsewhere::new();
    for n in 0..200 {
        other.copy_text(&format!("clip number {n}"));
    }
    let mut rig = other.open_shelf();
    let newest = rig.selected();
    rig.key(Key::End, Mods::default());
    rig.key(Key::Home, Mods::default());
    rig.settle();
    assert_eq!(rig.selected(), newest);

    // Return straight after End means the last clip.
    rig.key(Key::End, Mods::default());
    rig.key(Key::Enter, Mods::default());
    rig.settle();
    assert_eq!(rig.clipboard_text(), "clip number 0");
}

#[test]
fn a_copy_that_can_never_arrive_is_called_off_and_said() {
    let failed = FetchState::Failed {
        message: "The connection was lost".to_owned(),
    };
    for state in [FetchState::Gone, FetchState::Changed, failed] {
        let mut remote = Remote::new();
        remote.rig.command('c');
        remote.rig.settle();
        assert_eq!(remote.rig.rt.state.notice, Some(Notice::CopiesOnArrival));
        remote.answer(state.clone());
        let said = remote.rig.rt.state.notice.clone();
        assert!(
            said.is_some() && said != Some(Notice::CopiesOnArrival),
            "{state:?}: {said:?}"
        );
        // It turns up after all, long after. Nobody is waiting for it now.
        remote.arrive();
        remote.rig.settle();
        assert_eq!(remote.rig.clipboard_text(), "", "{state:?}");
    }
}

#[test]
fn a_paste_that_can_never_arrive_is_said_and_a_new_open_may_ask_again() {
    let mut remote = Remote::new();
    remote.ask();
    remote.answer(FetchState::Gone);
    assert_eq!(remote.rig.rt.state.notice, Some(Notice::CannotFetch));
    remote.rig.toggle();
    remote.rig.toggle();
    assert!(
        !matches!(remote.whereabouts(), Whereabouts::Gone(_)),
        "what was true then may not be now"
    );
}

#[test]
fn keys_are_pressed_once_the_window_is_off_the_screen_even_if_nobody_says_so() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.rt.update(|s, _| {
        // A window that was never put on the screen, so it says it is not there.
        s.app_handle = Some(crate::app(crate::spec()).handle());
    });
    rig.press(Key::Enter);
    rig.until("the panel has gone", |r| !r.rt.state.is_open());
    assert_eq!(rig.desk.paste_count(), 0, "it may still be going");
    rig.settle();
    rig.pass(20);
    rig.until("the keys are pressed", |r| r.desk.paste_count() == 1);
}

#[test]
fn numbers_on_the_cards_stay_with_them_while_command_is_held() {
    let (other, [_, bravo, _]) = abc();
    let mut rig = other.open_shelf();
    rig.rt
        .update(|s, tx| crate::ui::on_modifiers(s, command(), tx));
    let newer = rig.other.copy_text("newer");
    rig.announce_change();
    rig.until("it is listed", |r| r.order()[0] == newer);
    assert_eq!(rig.rt.state.number_of(bravo), Some(2));
    rig.command('2');
    rig.settle();
    assert_eq!(rig.clipboard_text(), "bravo");

    // Something else was typed, so they are counted again.
    rig.toggle();
    rig.settle();
    rig.rt
        .update(|s, tx| crate::ui::on_modifiers(s, command(), tx));
    rig.type_text("bravo");
    rig.settle();
    assert_eq!(rig.rt.state.number_of(bravo), Some(1));
}

#[test]
fn a_menu_still_deletes_its_clip_after_a_search_that_does_not_find_it() {
    let (other, [_, _, charlie]) = abc();
    let mut rig = other.open_shelf();
    rig.right_click(charlie);
    rig.at_once(move |s, tx| {
        s.search_edit = rune::TextEdit::new("bravo");
        s.search_if_edited(tx);
    });
    rig.settle();
    assert!(!rig.order().contains(&charlie));
    rig.rt.resolve_popup(Some("Delete")).unwrap();
    rig.settle();
    assert!(!rig.other.is_listed(charlie));
    assert_eq!(rig.rt.state.notice, Some(Notice::Deleted));
    rig.command('z');
    rig.settle();
    assert!(rig.other.is_listed(charlie));
}

#[test]
fn a_preview_left_open_shows_all_of_the_clip_a_new_search_finds() {
    let mut other = Elsewhere::new();
    let long = "bravo ".repeat(2_000);
    other.copy_text(&long);
    other.copy_text("charlie");
    let mut rig = other.open_shelf();
    rig.press(Key::Text(" ".to_owned()));
    rig.type_text("bravo");
    rig.settle();
    let shown = rig.rt.state.preview_full_text.as_deref();
    assert_eq!(shown.map(str::len), Some(long.len()));
}

#[test]
fn the_first_clip_to_arrive_in_an_empty_shelf_gets_the_ring() {
    let mut rig = Elsewhere::new().open_shelf();
    let first = rig.other.copy_text("the first ever");
    rig.announce_change();
    rig.until("it is listed", |r| r.order() == [first]);
    assert_eq!(rig.selected(), Some(first));
}

#[test]
fn other_work_gets_its_turn_on_the_way_to_the_last_clip() {
    let mut rig = long_history(6_000).open_shelf();
    rig.press(Key::End);
    rig.desk
        .simulate_user_copy(vec![rep(TEXT, b"copied")], None);
    rig.hear_copy();
    rig.until("the copy is kept", |r| {
        r.other.store.count_items(None).unwrap() == 6_002
    });
    rig.turn();
    let loaded = rig.rt.state.list.len();
    assert!(loaded < 6_000, "{loaded} were read first");
    rig.until("the last clip is selected", |r| {
        r.rt.state.list.selected_index() == Some(6_001)
    });
}

#[test]
fn letting_a_device_in_lets_in_the_one_on_screen() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    let clock = rig.other.clock.clone();
    for byte in ["ab", "cd"] {
        let (store, device) = (&rig.other.store, waiting_device(byte));
        store
            .request_peer(&device, "agent", clock.as_ref())
            .unwrap();
    }
    rig.announce_change();
    rig.until("both ask", |r| r.rt.state.pairing.len() == 2);
    let shown = rig.rt.state.pairing[0].endpoint_id.clone();
    let pressed = shown.clone();
    rig.at_once(move |s, _| {
        // Another device got in line before the button was pressed.
        s.pairing.reverse();
        s.answer_pairing(pressed, false);
    });
    rig.until("it is answered", |r| {
        r.other.store.list_pending_peers().unwrap().len() == 1
    });
    let left = &rig.other.store.list_pending_peers().unwrap()[0];
    assert_ne!(left.endpoint_id, shown, "the other one was refused");
}

#[test]
fn copy_then_delete_right_after_opening_copies_the_clip_that_had_the_ring() {
    let (other, [_, _, charlie]) = abc();
    let mut rig = other.start();
    rig.open_and_press([
        (Key::Command('c'), command()),
        (Key::Backspace, delete_keys()),
    ]);
    rig.settle();
    assert!(!rig.other.is_listed(charlie));
    assert_eq!(rig.clipboard_text(), "charlie");

    // The copy was asked for before the ring moved on to the clip that is deleted.
    let (other, [_, bravo, _]) = abc();
    let mut rig = other.start();
    rig.open_and_press([
        (Key::Command('c'), command()),
        (Key::Right, Mods::default()),
        (Key::Backspace, delete_keys()),
    ]);
    rig.settle();
    assert!(!rig.other.is_listed(bravo));
    assert_eq!(rig.clipboard_text(), "charlie");
}

/// macOS is asked four times a second whether anything was copied, so Shelf hears of its own copy
/// late.
#[test]
fn news_of_shelfs_own_copy_does_not_call_off_the_next_one() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.command('c');
    rig.settle();
    assert_eq!(rig.clipboard_text(), "charlie");
    assert!(!rig.rt.state.is_open());
    rig.toggle();
    rig.settle();
    rig.press(Key::Right);
    rig.at_once(move |s, tx| {
        let (key, mods) = (Key::Command('c'), command());
        s.handle_key_capture(&KeyEvent { key, mods }, tx);
        s.on_clipboard_change();
    });
    rig.settle();
    assert_eq!(rig.clipboard_text(), "bravo");

    let mut remote = Remote::new();
    remote.rig.press(Key::Right);
    remote.rig.command('c');
    remote.rig.settle();
    remote.rig.press(Key::Left);
    remote.rig.command('c');
    remote.rig.settle();
    remote.rig.at_once(|s, _| s.on_clipboard_change());
    remote.answer(FetchState::Fetching {
        received_bytes: 1,
        total_bytes: 7,
    });
    remote.arrive();
    remote.rig.settle();
    assert_eq!(remote.rig.clipboard_text(), "charlie");
}

#[test]
fn the_preview_follows_a_number_to_a_clip_that_has_to_be_fetched() {
    let mut remote = Remote::new();
    remote.rig.press(Key::Right);
    remote.rig.press(Key::Text(" ".to_owned()));
    remote.rig.settle();
    let shown = |r: &Remote| r.rig.rt.state.preview_full_text.clone();
    assert_eq!(shown(&remote).as_deref(), Some("bravo"));
    remote.rig.command('1');
    remote.rig.settle();
    assert_eq!(remote.rig.selected(), Some(remote.id));
    assert!(remote.rig.rt.state.is_open());
    assert_eq!(shown(&remote), None, "bravo's text under charlie's name");

    // The same when a search finds it while bravo's text is still on its way.
    let mut remote = Remote::new();
    remote.rig.press(Key::Right);
    remote.rig.at_once(|s, tx| {
        s.toggle_preview(tx);
        s.search_edit = rune::TextEdit::new("charlie");
        s.search_if_edited(tx);
    });
    remote.rig.settle();
    assert_eq!(remote.rig.selected(), Some(remote.id));
    assert_eq!(shown(&remote), None);
}

#[test]
fn a_preview_opened_before_the_first_answer_stays_on_its_clip() {
    let (other, [_, _, charlie]) = abc();
    let mut rig = other.start();
    rig.other.copy_text("delta");
    rig.open_and_press([(Key::Text(" ".to_owned()), Mods::default())]);
    rig.settle();
    assert_eq!(rig.selected(), Some(charlie));
    let shown = rig.rt.state.preview_full_text.as_deref();
    assert_eq!(shown, Some("charlie"));
}

#[test]
fn a_paste_asked_for_before_the_first_answer_still_waits_for_its_fetch() {
    // The clip to fetch is in this place when the shelf opens, and a newer one is on its way.
    for number in ['1', '2'] {
        let mut remote = Remote::new();
        if number == '2' {
            remote.rig.other.copy_text("delta");
            remote.rig.announce_change();
        }
        remote.rig.toggle();
        remote.rig.settle();
        let id = remote.id;
        remote.rig.at_once(move |s, _| {
            s.list.edit_card(id, |card| {
                card.away = Some(Away {
                    device: Some("MacBook".to_owned()),
                    missing_bytes: 7,
                });
            });
        });
        remote.rig.other.copy_text("echo");
        remote
            .rig
            .open_and_press([(Key::Command(number), command())]);
        remote.rig.settle();
        remote.answer(FetchState::Fetching {
            received_bytes: 1,
            total_bytes: 7,
        });
        remote.arrive();
        remote.rig.settle();
        assert_eq!(remote.rig.clipboard_text(), "charlie", "⌘{number}");
    }
}

/// More clips than a page, so the oldest is listed without its card at first.
fn long(drawn_menus: bool) -> (Rig, ItemId) {
    let mut other = Elsewhere::new();
    let oldest = other.copy_text("the very first");
    for n in 0..200 {
        other.copy_text(&format!("clip number {n}"));
    }
    let mut rig = other.start_with(drawn_menus);
    rig.toggle();
    rig.settle();
    (rig, oldest)
}

#[test]
fn keys_right_after_end_act_on_the_last_clip() {
    let (mut rig, oldest) = long(false);
    rig.key(Key::End, Mods::default());
    rig.command('s');
    rig.until("it is starred", |r| r.other.item(oldest).is_saved);
    assert_eq!(rig.selected(), Some(oldest));

    let (mut rig, oldest) = long(false);
    rig.key(Key::End, Mods::default());
    rig.command('c');
    rig.key(Key::Backspace, delete_keys());
    rig.until("it is deleted", |r| !r.other.is_listed(oldest));
    rig.settle();
    assert_eq!(rig.clipboard_text(), "the very first");

    let (mut rig, oldest) = long(true);
    rig.key(Key::End, Mods::default());
    rig.key(Key::ContextMenu, Mods::default());
    rig.until("its menu opens", |r| {
        r.rt.state.menu.as_ref().map(|m| m.id) == Some(oldest)
    });
}

#[test]
fn a_number_pastes_a_card_that_was_let_go_while_scrolled_far_away() {
    let (mut rig, _) = long(false);
    rig.press(Key::End);
    rig.settle();
    let second = rig.order()[1];
    assert!(rig.rt.state.list.card(second).is_none(), "it was let go");
    rig.command('2');
    rig.until("it is pasted", |r| r.clipboard_text() == "clip number 198");
}

#[test]
fn a_star_that_had_no_clip_yet_when_the_person_went_on_is_said() {
    let (mut rig, oldest) = long(false);
    rig.at_once(move |s, tx| {
        for (key, mods) in [
            (Key::End, Mods::default()),
            (Key::Command('s'), command()),
            (Key::Home, Mods::default()),
        ] {
            s.handle_key_capture(&KeyEvent { key, mods }, tx);
        }
    });
    rig.settle();
    assert!(!rig.other.item(oldest).is_saved);
    assert!(rig.rt.state.notice.is_some(), "neither starred nor said");

    let (mut rig, _) = long(false);
    // Exercise the async SQLite `Query` fallback race when `MemIndex` is not yet ready.
    rig.rt.state.mem_index = None;
    rig.at_once(move |s, tx| {
        for text in ["clip number 7", "clip number 8"] {
            s.search_edit = rune::TextEdit::new(text);
            s.search_if_edited(tx);
            if text.ends_with('7') {
                let (key, mods) = (Key::Command('s'), command());
                s.handle_key_capture(&KeyEvent { key, mods }, tx);
            }
        }
    });
    rig.settle();
    assert!(rig.rt.state.notice.is_some(), "neither starred nor said");
}

#[test]
fn return_and_then_shift_return_pastes_plain_text() {
    let (other, _) = abc_with_formatting();
    let mut rig = other.open_shelf();
    rig.press(Key::Right);
    let shift = Mods {
        shift: true,
        ..Mods::default()
    };
    rig.at_once(move |s, tx| {
        for mods in [Mods::default(), shift] {
            let key = Key::Enter;
            s.handle_key_capture(&KeyEvent { key, mods }, tx);
        }
    });
    rig.settle();
    assert_eq!(rig.clipboard_text(), "bravo");
    assert_eq!(rig.formats(), [TEXT], "the last one asked for");
}

#[test]
fn of_two_pastes_waiting_for_an_answer_the_last_one_counts() {
    let mut other = Elsewhere::new();
    for text in ["apple one", "pear", "apple two"] {
        other.copy_text(text);
    }
    let mut rig = other.open_shelf();
    rig.at_once(move |s, tx| {
        s.search_edit = rune::TextEdit::new("apple");
        for digit in ['2', '1'] {
            let (key, mods) = (Key::Command(digit), command());
            s.handle_key_capture(&KeyEvent { key, mods }, tx);
        }
    });
    rig.settle();
    assert_eq!(rig.clipboard_text(), "apple two");
}

#[test]
fn two_deletes_right_after_end_take_the_last_two_clips() {
    let (mut rig, oldest) = long(false);
    let all = rig.other.store.count_items(None).unwrap();
    rig.at_once(move |s, tx| {
        for (key, mods) in [
            (Key::End, Mods::default()),
            (Key::Backspace, delete_keys()),
            (Key::Backspace, delete_keys()),
        ] {
            s.handle_key_capture(&KeyEvent { key, mods }, tx);
        }
    });
    rig.until("both are deleted", |r| {
        r.other.store.count_items(None).unwrap() == all - 2
    });
    assert!(!rig.other.is_listed(oldest));
}

#[test]
fn holding_the_delete_keys_deletes_one_clip() {
    let (other, ids) = abc();
    let mut rig = other.open_shelf();
    let listed = |r: &Rig| ids.iter().filter(|id| r.other.is_listed(**id)).count();
    let held = || KeyEvent {
        key: Key::Backspace,
        mods: command(),
    };
    rig.rt.key(held());
    for _ in 0..3 {
        rig.rt.repeat_key(held());
        rig.turn();
    }
    rig.settle();
    assert_eq!(listed(&rig), 2);

    // Held to clear the search box, they do not go on to delete.
    rig.type_text("alpha");
    rig.settle();
    rig.rt.key(held());
    for _ in 0..3 {
        rig.rt.repeat_key(held());
        rig.turn();
    }
    rig.settle();
    assert_eq!(rig.rt.state.search_edit.text, "");
    assert_eq!(listed(&rig), 2);
}

#[test]
fn a_page_opened_right_after_typing_is_that_of_the_clip_searched_for() {
    let mut other = Elsewhere::new();
    for (words, page) in [
        ("bravo", "https://bravo.example/b"),
        ("charlie", "https://charlie.example/c"),
    ] {
        other.copy(&[&[(TEXT, words.as_bytes()), (PAGE, page.as_bytes())]]);
    }
    let mut rig = other.open_shelf();
    rig.type_text("bravo");
    rig.command('o');
    rig.until("Shelf makes way for the page", |r| !r.rt.state.is_open());
    let opened = rig.rt.take_url_requests();
    assert_eq!(opened, ["https://bravo.example/b#:~:text=bravo"]);
}
