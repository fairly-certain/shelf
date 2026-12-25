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
            s.toggle_shelf(tx);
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
    rig.at_once(|s, tx| {
        s.set_filter(FilterTab::Links, tx);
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
    rig.open_and_press([(Key::Right, Mods::default())]);
    rig.settle();
    assert_eq!(rig.selected(), None);
    rig.press(Key::Enter);
    rig.settle();
    assert_eq!(rig.clipboard_text(), "");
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
        s.toggle_shelf(tx);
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
    let (other, [_, bravo, _]) = abc();
    let mut rig = other.open_shelf();
    rig.type_text("bravo");
    rig.key(Key::Backspace, delete_keys());
    rig.command('z');
    rig.settle();
    assert!(rig.other.is_listed(bravo));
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
    assert_eq!(rig.rt.state.notice, Some(Notice::PasteYourself));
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
    rig.until("the panel has gone", |r| r.rt.state.panel == Panel::Hidden);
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
    rig.type_text("bravo");
    // Charlie is still on screen.
    rig.right_click(charlie);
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
