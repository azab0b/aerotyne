//! `View` -> Slint structs, and updating Slint models without rebuilding them.
use crate::view::{self, Kind};
use crate::{Guard, Heart, Level, Page, Row, RowKind, Screen, Tone};
use slint::{Model, ModelRc, SharedString, VecModel};
use std::collections::HashMap;

/// Models compare by identity, so equal option lists must be the same model for rows to compare equal.
#[derive(Default)]
pub struct Options(HashMap<Vec<String>, ModelRc<SharedString>>);

impl Options {
    fn get(&mut self, labels: &[String]) -> ModelRc<SharedString> {
        if let Some(m) = self.0.get(labels) {
            return m.clone();
        }
        let m = ModelRc::new(labels.iter().map(SharedString::from).collect::<VecModel<_>>());
        self.0.insert(labels.to_vec(), m.clone());
        m
    }

    pub fn row(&mut self, r: &view::Row) -> Row {
        let mut out = Row {
            id: r.key as i32,
            title: r.title.into(),
            sub: r.sub.as_str().into(),
            enabled: r.enabled,
            options: self.get(&[]),
            kind: RowKind::Toggle,
            on: false,
            value: -1,
            text: r.undo.into(),
            mint: r.mint,
        };
        match &r.kind {
            Kind::Toggle(on) => out.on = *on,
            Kind::Choice(labels, at) => {
                out.kind = RowKind::Choice;
                out.options = self.get(labels);
                out.value = at.map_or(-1, |i| i as i32);
            }
            Kind::Slider(v) => (out.kind, out.value) = (RowKind::Slider, *v),
            Kind::Info(t) => (out.kind, out.text) = (RowKind::Info, t.into()),
            Kind::Edit(t) => (out.kind, out.text) = (RowKind::Edit, t.into()),
            Kind::Action(t) => (out.kind, out.text) = (RowKind::Action, (*t).into()),
        }
        out
    }

    pub fn rows(&mut self, rows: &[view::Row]) -> Vec<Row> {
        rows.iter().map(|r| self.row(r)).collect()
    }
}

pub fn screen(s: view::Screen) -> Screen {
    match s {
        view::Screen::Starting => Screen::Starting,
        view::Screen::Unavailable => Screen::Unavailable,
        view::Screen::PoweredOff => Screen::PoweredOff,
        view::Screen::Empty => Screen::Empty,
        view::Screen::Device => Screen::Device,
    }
}

pub fn page(p: &view::Page) -> Page {
    Page {
        addr: p.addr.as_str().into(),
        name: p.name.as_str().into(),
        sub: p.sub.as_str().into(),
        error: p.error.as_str().into(),
        connected: p.connected,
        headset: p.headset,
        has_modes: p.mode.is_some(),
        has_strength: p.strength.is_some(),
        has_controls: !p.controls.is_empty(),
    }
}

pub fn level(l: &view::Level) -> Level {
    Level {
        label: l.label.as_str().into(),
        percent: l.percent.into(),
        tone: match l.tone {
            view::Tone::Good => Tone::Good,
            view::Tone::Charging => Tone::Charging,
            view::Tone::Low => Tone::Low,
        },
    }
}

pub fn heart(h: &view::Heart) -> Heart {
    Heart {
        id: view::Key::Heart as i32,
        shown: h.shown,
        on: h.on,
        live: h.live,
        enabled: h.enabled,
        value: h.value.as_str().into(),
        caption: h.caption.as_str().into(),
    }
}

pub fn guard(g: Option<&view::Guard>) -> Guard {
    let id = view::Key::Guard as i32;
    g.map_or(Guard { id, ..Default::default() }, |g| Guard {
        id,
        shown: true,
        holding: g.holding,
        on: g.on,
        title: g.title.as_str().into(),
        sub: g.sub.as_str().into(),
    })
}

/// Turns `model` into `new` with the fewest row changes. Rows keep their UI element (and with it
/// focus and running animations) as long as their key stays.
pub fn sync<T: Clone + PartialEq + 'static, K: PartialEq>(model: &VecModel<T>, new: Vec<T>, key: impl Fn(&T) -> K) {
    for i in 0..new.len() {
        while let Some(old) = model.row_data(i) {
            if key(&old) == key(&new[i]) || new[i + 1..].iter().any(|n| key(n) == key(&old)) {
                break;
            }
            model.remove(i);
        }
        match model.row_data(i) {
            Some(old) if key(&old) == key(&new[i]) => {
                if old != new[i] {
                    model.set_row_data(i, new[i].clone());
                }
            }
            _ => model.insert(i, new[i].clone()),
        }
    }
    while model.row_count() > new.len() {
        model.remove(model.row_count() - 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_reaches_any_target() {
        let lists: [&[(i32, i32)]; 7] = [
            &[], &[(1, 0), (2, 0), (3, 0)], &[(1, 0), (9, 0), (2, 1), (3, 0)], &[(3, 0), (1, 0)],
            &[(5, 5)], &[(1, 1), (3, 0), (2, 0)], &[(2, 0), (3, 3), (1, 1), (7, 7)],
        ];
        for a in lists {
            for b in lists {
                let m = VecModel::from(a.to_vec());
                sync(&m, b.to_vec(), |r| r.0);
                assert_eq!(m.iter().collect::<Vec<_>>(), b);
            }
        }
    }

    #[test]
    fn equal_rows_convert_to_equal_structs() {
        let mut o = Options::default();
        let r = view::Row {
            key: view::Key::Mic, title: "Microphone", sub: String::new(), enabled: true, undo: "", mint: false,
            kind: Kind::Choice(vec!["Left".into(), "Right".into()], None),
        };
        let a = o.row(&r);
        assert_eq!(a, o.row(&r));
        assert_eq!((a.kind, a.value, a.options.row_count()), (RowKind::Choice, -1, 2));
    }
}
