use std::sync::Arc;

use pathfinder_geometry::vector::vec2f;
use warp_core::ui::appearance::Appearance;
use warp_features::FeatureFlag;
use warpui::platform::WindowStyle;
use warpui::{App, Entity, Event, TypedActionView, View};
use warpui_core::event::ModifiersState;

use super::super::{
    CurrentImageState, Lightbox, LightboxImage, LightboxImageSource, Options, Params,
};
use super::*;
use crate::Component;

#[test]
fn zoom_keeps_the_viewport_center_on_the_image() {
    let state = ViewportState::default();
    state.viewport_size.set(vec2f(400., 300.));
    state.fitted_size.set(vec2f(400., 200.));

    state.zoom_by(2.);

    assert_eq!(state.horizontal.scroll_start().as_f32(), 200.);
    assert_eq!(state.vertical.scroll_start().as_f32(), 50.);
}

#[test]
fn zoom_is_bounded_and_cannot_scroll_a_fitted_image() {
    let state = ViewportState::default();
    state.viewport_size.set(vec2f(400., 300.));
    state.fitted_size.set(vec2f(400., 200.));
    state.zoom_by(100.);
    assert_eq!(state.zoom.get(), 32.);

    state.zoom_by(0.);

    assert_eq!(state.zoom.get(), 1.);
    assert_eq!(state.horizontal.scroll_start().as_f32(), 0.);
    assert_eq!(state.vertical.scroll_start().as_f32(), 0.);
}

#[test]
fn fit_resets_zoom_and_both_scroll_positions() {
    let state = ViewportState::default();
    state.viewport_size.set(vec2f(400., 300.));
    state.fitted_size.set(vec2f(400., 200.));
    state.zoom_by(2.);

    state.reset();

    assert_eq!(state.zoom.get(), 1.);
    assert_eq!(state.horizontal.scroll_start().as_f32(), 0.);
    assert_eq!(state.vertical.scroll_start().as_f32(), 0.);
}

struct ViewportView {
    lightbox: Lightbox,
}

impl TypedActionView for ViewportView {
    type Action = ();
}

impl Entity for ViewportView {
    type Event = ();
}

impl View for ViewportView {
    fn ui_name() -> &'static str {
        "LightboxViewportTest"
    }

    fn render(&self, _: &AppContext) -> Box<dyn Element> {
        ConstrainedBox::new(self.lightbox.render(
            &Appearance::mock(),
            Params {
                images: &[LightboxImage {
                    source: LightboxImageSource::Resolved {
                        asset_source: AssetSource::Raw {
                            id: "diagram".into(),
                        },
                    },
                    description: None,
                }],
                current_index: 0,
                on_dismiss: Arc::new(|_, _| {}),
                current_image_state: CurrentImageState::Loaded {
                    native_size: vec2f(800., 600.),
                },
                options: Options {
                    dismiss_keystroke: None,
                    on_navigate: None,
                    on_download: None,
                },
            },
        ))
        .with_width(400.)
        .with_height(300.)
        .finish()
    }
}

#[test]
fn enabled_lightbox_zooms_and_pans_while_disabled_lightbox_ignores_wheel() {
    App::test((), |mut app| async move {
        let flag = FeatureFlag::LightboxZoom.override_enabled(false);
        let state = ViewportState::default();
        let (window_id, view) = app.add_window(WindowStyle::NotStealFocus, |_| ViewportView {
            lightbox: Lightbox {
                viewport: state.clone(),
                ..Default::default()
            },
        });
        view.update(&mut app, |_, ctx| ctx.notify());
        let presenter = app.presenter(window_id).unwrap();
        app.update(|ctx| {
            presenter.borrow_mut().dispatch_event(
                Event::ScrollWheel {
                    position: vec2f(200., 150.),
                    delta: vec2f(0., 20.),
                    precise: true,
                    modifiers: ModifiersState {
                        ctrl: true,
                        ..Default::default()
                    },
                },
                ctx,
            );
        });
        assert_eq!(state.zoom.get(), 1.);

        drop(flag);
        let _flag = FeatureFlag::LightboxZoom.override_enabled(true);
        view.update(&mut app, |_, ctx| ctx.notify());
        app.update(|ctx| {
            presenter.borrow_mut().dispatch_event(
                Event::ScrollWheel {
                    position: vec2f(200., 150.),
                    delta: vec2f(0., 20.),
                    precise: true,
                    modifiers: ModifiersState {
                        ctrl: true,
                        ..Default::default()
                    },
                },
                ctx,
            );
        });
        view.update(&mut app, |_, ctx| ctx.notify());
        let zoom = state.zoom.get();
        assert!(zoom > 1.);
        let horizontal = state.horizontal.scroll_start().as_f32();
        let vertical = state.vertical.scroll_start().as_f32();

        app.update(|ctx| {
            presenter.borrow_mut().dispatch_event(
                Event::ScrollWheel {
                    position: vec2f(200., 150.),
                    delta: vec2f(-5., -5.),
                    precise: true,
                    modifiers: Default::default(),
                },
                ctx,
            );
        });

        assert_eq!(state.zoom.get(), zoom);
        assert_eq!(state.horizontal.scroll_start().as_f32(), horizontal + 5.);
        assert_eq!(state.vertical.scroll_start().as_f32(), vertical + 5.);
    });
}
