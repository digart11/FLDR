use super::*;
use atlas_win_space::quick_view::Transport;
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use std::time::Duration;

/// Slider entities belong to one media session. Playback updates may advance
/// the timeline, but cannot move a thumb while the user is dragging it.
pub(super) struct Sliders {
    timeline: Entity<SliderState>,
    volume: Entity<SliderState>,
    seeking: Option<f32>,
    adjusting: bool,
}

impl Sliders {
    pub(super) fn new(cx: &mut Context<Viewer>) -> Self {
        let timeline = cx.new(|_| SliderState::new().max(1.).step(0.00001));
        let volume = cx.new(|_| SliderState::new().max(1.).step(0.01));
        cx.subscribe(&timeline, |viewer, source, event, cx| {
            let Some(player) = viewer.player.as_mut() else { return; };
            if player.sliders.timeline != source { return; }
            match event {
                SliderEvent::Change(value) => player.sliders.seeking = Some(value.end()),
                SliderEvent::Release(value) => {
                    player.sliders.seeking = None;
                    player.seek(value.end());
                }
            }
            cx.notify();
        }).detach();

        let mut last_preview: Option<Instant> = None;
        cx.subscribe(&volume, move |viewer, source, event, cx| {
            let Some(player) = viewer.player.as_mut() else { return; };
            if player.sliders.volume != source { return; }
            match event {
                SliderEvent::Change(value) => {
                    player.sliders.adjusting = true;
                    // Give live feedback without filling the command queue or
                    // writing preferences on each pointer movement.
                    if last_preview.is_none_or(|t| t.elapsed() >= Duration::from_millis(50)) {
                        player.volume(value.end(), false);
                        last_preview = Some(Instant::now());
                    }
                }
                SliderEvent::Release(value) => {
                    player.sliders.adjusting = false;
                    player.volume(value.end(), true);
                    last_preview = None;
                }
            }
            cx.notify();
        }).detach();
        Self { timeline, volume, seeking: None, adjusting: false }
    }

    pub(super) fn sync(&self, state: Transport, w: &mut Window, cx: &mut Context<Viewer>) {
        let progress = state.progress.unwrap_or(0.);
        for (slider, dragging, value) in [
            (&self.timeline, self.seeking.is_some(), progress),
            (&self.volume, self.adjusting, state.volume as f32),
        ] {
            let value = value.clamp(0., 1.);
            if !dragging && slider.read(cx).value().end() != value {
                slider.update(cx, |s, cx| s.set_value(SliderValue::Single(value), w, cx));
            }
        }
    }
}

fn clock(seconds: i64, hours: bool) -> String {
    let s = seconds.max(0);
    if hours {
        format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

impl Viewer {
    pub(super) fn playback_row(&self, w: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let player = self.player.as_ref()?;
        // Reserve the controls while the native decoder opens.
        let pending = player.state.is_none();
        if pending && self.active.as_ref().is_some_and(|frame| !frame.video) {
            return None;
        }
        let state = player.state.unwrap_or_default();
        let sliders = &player.sliders;
        let compact = w.viewport_size().width < px(760.);
        let elapsed = sliders.seeking.map_or(state.seconds, |v| {
            (v as f64 * state.duration as f64).round() as i64
        });
        let hours = state.duration >= 3600;
        let time = format!("{} / {}", clock(elapsed, hours), clock(state.duration, hours));
        let level = sliders.volume.read(cx).value().end();
        let transport = |key: &'static str, icon: Icon, tip: &'static str| {
            footer_button(key).icon(icon).tooltip(tip)
                .on_click(cx.listener(move |this, _, _, cx| this.transport(key, cx)))
        };
        let play = if state.playing { IconName::Pause } else { IconName::Play };
        let speaker = if state.muted || level == 0. { "icons/muted.svg" } else { "icons/speaker.svg" };
        let autoplay = self.prefs.autoplay;
        let toggle = if autoplay { "icons/autoplay-on.svg" } else { "icons/autoplay-off.svg" };
        let volume_tip = format!("Volume · {:.0}%", level * 100.);
        let row = h_flex().w_full().flex_shrink_0().items_center()
            .when(pending, |row| row.invisible())
            .gap(px(if compact { 6. } else { 10. }))
            .child(h_flex().flex_shrink_0().gap_0p5()
                .child(transport("j", Icon::default().path("icons/back-ten.svg"), "Back 10 seconds (J)"))
                .child(transport("k", Icon::new(play), if state.playing { "Pause (K)" } else { "Play (K)" }))
                .child(transport("l", Icon::default().path("icons/forward-ten.svg"), "Forward 10 seconds (L)")))
            .child(div().id("seek").flex().flex_1().min_w(px(48.)).mx_1()
                .tooltip(|w,cx| gpui_component::tooltip::Tooltip::new("Click or drag to seek").build(w,cx))
                .child(Slider::new(&sliders.timeline).disabled(state.progress.is_none())))
            .child(div().flex_shrink_0().text_xs().whitespace_nowrap()
                .font_family("Geist Mono").child(time))
            .child(h_flex().gap_1().flex_shrink_0()
                .child(transport("m", Icon::default().path(speaker),
                    if state.muted { "Unmute (M)" } else { "Mute (M)" }))
                .child(div().id("volume").flex().w(px(if compact { 64. } else { 88. })).mr_1()
                    .tooltip(move |w,cx| gpui_component::tooltip::Tooltip::new(volume_tip.clone()).build(w,cx))
                    .child(Slider::new(&sliders.volume))))
            .child(footer_button("autoplay").icon(Icon::default().path(toggle))
                .selected(autoplay)
                .tooltip(if autoplay { "Autoplay on · Click to disable" } else { "Autoplay off · Click to enable" })
                .on_click(cx.listener(|this,_,_,cx| {
                    this.prefs.autoplay = !this.prefs.autoplay;
                    this.save_preferences(cx);
                    cx.notify();
                })));
        Some(row.into_any_element())
    }
}
