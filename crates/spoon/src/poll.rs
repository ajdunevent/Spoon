//! Polls: asking the room something, and voting.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use adw::{glib, gtk};
use spoon_dbus::Dict;

use crate::i18n::{fill, gettext, ngettext};
use crate::util::{flag, number, text};
use crate::window::Window;

/// As many as Matrix allows.
const MOST: usize = 20;

struct Answer {
    id: String,
    text: String,
    votes: u32,
    mine: bool,
}

fn answers(m: &Dict) -> Vec<Answer> {
    let all: Option<Vec<(String, String, u32, bool)>> = m
        .get("poll-answers")
        .and_then(|v| v.try_clone().ok()?.try_into().ok());
    all.unwrap_or_default()
        .into_iter()
        .map(|(id, text, votes, mine)| Answer {
            id,
            text,
            votes,
            mine,
        })
        .collect()
}

/// The poll in a message, to vote in. `vote`: with these answers from now on.
pub fn card(m: &Dict, vote: impl Fn(Vec<String>) + 'static) -> gtk::Box {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .css_classes(["poll"])
        .build();
    card.append(
        &gtk::Label::builder()
            .label(text(m, "poll-question"))
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .css_classes(["heading"])
            .build(),
    );
    let (ended, hidden) = (flag(m, "poll-ended"), flag(m, "poll-hidden"));
    let choices = number(m, "poll-choices");
    let voters = number(m, "poll-voters");
    if choices > 1 && !ended {
        card.append(
            &gtk::Label::builder()
                .label(gettext("Several answers are allowed"))
                .xalign(0.0)
                .css_classes(["caption", "dim-label"])
                .build(),
        );
    }
    let answers = answers(m);
    let voted = answers.iter().any(|a| a.mine);
    let chosen: Vec<String> = answers
        .iter()
        .filter(|a| a.mine)
        .map(|a| a.id.clone())
        .collect();
    let most = answers.iter().map(|a| a.votes).max().unwrap_or(0);
    // How it stands shows once it can't sway one's own vote.
    let counts = ended || (voted && !hidden);
    let vote = Rc::new(vote);
    for answer in answers {
        let line = gtk::Label::builder()
            .label(&answer.text)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .hexpand(true)
            .build();
        let all = crate::beside::beside(&line, 8, gtk::Align::Start, true);
        let mark = match (ended && answer.votes == most && most > 0, answer.mine) {
            (true, _) => "emblem-default-symbolic",
            (_, true) => "object-select-symbolic",
            _ => "",
        };
        if !mark.is_empty() {
            all.append(&gtk::Image::from_icon_name(mark));
        }
        if counts {
            all.append(
                &gtk::Label::builder()
                    .label(answer.votes.to_string())
                    .css_classes(["numeric", "dim-label"])
                    .build(),
            );
        }
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .build();
        content.append(&all);
        if counts {
            content.append(
                &gtk::ProgressBar::builder()
                    .fraction(match voters {
                        0 => 0.0,
                        all => f64::from(answer.votes) / all as f64,
                    })
                    .build(),
            );
        }
        let button = gtk::Button::builder()
            .child(&content)
            .css_classes(["poll-answer"])
            .build();
        if answer.mine {
            button.add_css_class("chosen");
        }
        if ended {
            button.set_can_target(false);
            button.set_focusable(false);
        }
        let (vote, chosen) = (vote.clone(), chosen.clone());
        button.connect_clicked(move |_| {
            vote(choose(&chosen, &answer.id, choices));
        });
        card.append(&button);
    }
    let count = ngettext("{count} vote", "{count} votes", voters as u32);
    let count = fill(&count, &[("count", &voters.to_string())]);
    let state = if ended {
        fill(&gettext("Ended with {votes}"), &[("votes", &count)])
    } else if hidden {
        gettext("The result shows once the poll has ended")
    } else if voters > 0 && !voted {
        fill(
            &gettext("{votes}. Vote to see the result."),
            &[("votes", &count)],
        )
    } else {
        count
    };
    card.append(
        &gtk::Label::builder()
            .label(state)
            .wrap(true)
            .xalign(0.0)
            .css_classes(["caption", "dim-label"])
            .build(),
    );
    card
}

/// The answers chosen after a click on one.
fn choose(chosen: &[String], clicked: &str, choices: i64) -> Vec<String> {
    let mut now = chosen.to_vec();
    if let Some(i) = now.iter().position(|id| id == clicked) {
        now.remove(i);
    } else if choices <= 1 {
        now = vec![clicked.to_owned()];
    } else {
        now.push(clicked.to_owned());
        // One too many: the first gives way.
        if now.len() as i64 > choices {
            now.remove(0);
        }
    }
    now
}

/// How a poll ended, for apps that don't know polls.
pub fn outcome(m: &Dict) -> String {
    let best = answers(m).into_iter().filter(|a| a.votes > 0);
    match best.max_by_key(|a| a.votes) {
        Some(best) => fill(
            &gettext("The poll has ended. Top answer: {answer}"),
            &[("answer", &best.text)],
        ),
        None => gettext("The poll has ended."),
    }
}

/// Asks what to ask. `send`: the question, the answers, whether several may
/// be chosen, and whether the votes stay hidden until it ends.
pub fn create(window: &Rc<Window>, send: impl Fn(String, Vec<String>, bool, bool) + 'static) {
    let question = adw::EntryRow::builder().title(gettext("Question")).build();
    let ask = adw::PreferencesGroup::new();
    ask.add(&question);
    let answers = adw::PreferencesGroup::builder()
        .title(gettext("Answers"))
        .build();
    let several = adw::SwitchRow::builder()
        .title(gettext("Several Answers Allowed"))
        .build();
    let hidden = adw::SwitchRow::builder()
        .title(gettext("Hide Votes Until It Ends"))
        .build();
    let options = adw::PreferencesGroup::new();
    options.add(&several);
    options.add(&hidden);
    let page = adw::PreferencesPage::new();
    page.add(&ask);
    page.add(&answers);
    page.add(&options);
    let create = gtk::Button::builder()
        .label(gettext("_Send"))
        .use_underline(true)
        .sensitive(false)
        .css_classes(["suggested-action"])
        .build();
    let cancel = gtk::Button::builder()
        .label(gettext("_Cancel"))
        .use_underline(true)
        .build();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&create);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&page));
    let dialog = adw::Dialog::builder()
        .title(gettext("New Poll"))
        .content_width(440)
        .content_height(560)
        .child(&view)
        .build();

    let rows: Rc<RefCell<Vec<adw::EntryRow>>> = Rc::default();
    let written = {
        let rows = rows.clone();
        move || -> Vec<String> {
            let all = rows.borrow();
            let texts = all.iter().map(|r| r.text().trim().to_owned());
            texts.filter(|t| !t.is_empty()).collect()
        }
    };
    let check = {
        let (question, written, create) = (question.clone(), written.clone(), create.clone());
        move || {
            let enough = written().len() >= 2;
            create.set_sensitive(enough && !question.text().trim().is_empty());
        }
    };
    let c = check.clone();
    question.connect_changed(move |_| c());
    add_row(&answers, &rows, &check);
    add_row(&answers, &rows, &check);

    let r = rows.clone();
    question.connect_entry_activated(move |_| {
        let first = r.borrow().first().cloned();
        if let Some(first) = first {
            first.grab_focus();
        }
    });

    let d = dialog.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(d) = d.upgrade() {
            d.close();
        }
    });
    let d = dialog.downgrade();
    let q = question.clone();
    create.connect_clicked(move |_| {
        send(
            q.text().trim().to_owned(),
            written(),
            several.is_active(),
            hidden.is_active(),
        );
        if let Some(d) = d.upgrade() {
            d.close();
        }
    });
    dialog.present(Some(&window.window));
    question.grab_focus();
}

/// Another line for an answer. The last one brings the next as it's written.
fn add_row(
    group: &adw::PreferencesGroup,
    rows: &Rc<RefCell<Vec<adw::EntryRow>>>,
    check: &(impl Fn() + Clone + 'static),
) {
    let place = (rows.borrow().len() + 1).to_string();
    let row = adw::EntryRow::builder()
        .title(fill(&gettext("Answer {number}"), &[("number", &place)]))
        .build();
    group.add(&row);
    rows.borrow_mut().push(row.clone());
    let weak = Rc::downgrade(rows);
    row.connect_entry_activated(move |row| {
        let Some(rows) = weak.upgrade() else { return };
        let next = rows
            .borrow()
            .iter()
            .skip_while(|r| *r != row)
            .nth(1)
            .cloned();
        if let Some(next) = next {
            next.grab_focus();
        }
    });
    let (group, weak, check) = (group.downgrade(), Rc::downgrade(rows), check.clone());
    row.connect_changed(move |row| {
        check();
        let (Some(group), Some(rows)) = (group.upgrade(), weak.upgrade()) else {
            return;
        };
        let last = rows.borrow().last() == Some(row);
        if last && !row.text().is_empty() && rows.borrow().len() < MOST {
            // Not while this one is being written to.
            let check = check.clone();
            glib::idle_add_local_once(move || add_row(&group, &rows, &check));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::choose;

    #[test]
    fn choosing() {
        let ids = |all: &[&str]| all.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(choose(&[], "a", 1), ids(&["a"]));
        assert_eq!(choose(&ids(&["a"]), "b", 1), ids(&["b"]));
        assert_eq!(choose(&ids(&["a"]), "a", 1), ids(&[]));
        assert_eq!(choose(&ids(&["a"]), "b", 2), ids(&["a", "b"]));
        assert_eq!(choose(&ids(&["a", "b"]), "c", 2), ids(&["b", "c"]));
        assert_eq!(choose(&ids(&["a", "b"]), "a", 2), ids(&["b"]));
    }
}
