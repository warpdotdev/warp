use pathfinder_geometry::vector::vec2f;
use warpui::platform::WindowStyle;
use warpui::{App, Entity, Event, TypedActionView, View};
use warpui_core::event::ModifiersState;

use super::*;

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
    state: ViewportState,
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
        ConstrainedBox::new(
            ImageViewport::new(
                AssetSource::Raw {
                    id: "diagram".into(),
                },
                vec2f(800., 600.),
                self.state.clone(),
            )
            .finish(),
        )
        .with_width(400.)
        .with_height(300.)
        .finish()
    }
}

#[test]
fn control_wheel_zooms_and_plain_wheel_pans_both_axes() {
    App::test((), |mut app| async move {
        let state = ViewportState::default();
        let (window_id, view) = app.add_window(WindowStyle::NotStealFocus, |_| ViewportView {
            state: state.clone(),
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
