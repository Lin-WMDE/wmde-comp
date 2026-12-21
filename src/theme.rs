// insert into the event loop, a watcher for the theme & theme mode for changes

// update a Arc<Mutex<Theme>> in the state on change of the theme and mark all interfaces for a redraw.

use calloop::LoopHandle;
use cosmic::cosmic_theme::{Theme, ThemeMode, palette};

use crate::state::State;

pub(crate) fn _group_color(theme: &Theme) -> [f32; 3] {
    let neutral_8 = theme.palette.neutral_8;
    [neutral_8.red, neutral_8.green, neutral_8.blue]
}

pub(crate) fn active_window_hint(theme: &Theme) -> palette::Srgba {
    if let Some(hint) = theme.window_hint {
        palette::Srgba::from(hint)
    } else {
        theme.accent_color()
    }
}

/// WMDE: gives the theme to the widgets of libcosmic. They read the interface font (and some radii
/// and colors) from its process-wide theme, not from the one they are drawn with. An application's
/// runtime keeps that theme current; the compositor has no such runtime, and without this every
/// title bar and menu keeps the built-in dark theme and its font.
fn share_with_widgets(theme: &cosmic::Theme) {
    cosmic::theme::set_active(theme.clone());
}

pub fn watch_theme(handle: LoopHandle<'_, State>) -> Result<(), cosmic_config::Error> {
    let theme = cosmic::theme::system_preference();
    cosmic::icon_theme::set_default(theme.cosmic().icon_theme.clone());
    share_with_widgets(&theme);

    let (ping_tx, ping_rx) = calloop::ping::make_ping().unwrap();
    let config_mode_helper = ThemeMode::config()?;
    let config_dark_helper = Theme::dark_config()?;
    let config_light_helper = Theme::light_config()?;

    if let Err(e) = handle.insert_source(ping_rx, move |_, _, state| {
        let new_theme = cosmic::theme::system_preference();

        let icon_theme_changed =
            state.common.theme.cosmic().icon_theme != new_theme.cosmic().icon_theme;

        // WMDE: compare with the theme the compositor holds now, not the one read at start-up;
        // upstream compared with the captured start-up theme, so switching back to it
        // (dark -> light -> dark) was never applied to title bars, menus, the backdrop and shadows.
        if state.common.theme.theme_type != new_theme.theme_type {
            state.common.theme = new_theme;
            let theme = state.common.theme.clone();
            // Before the windows: they rebuild their title bars right away.
            share_with_widgets(&theme);
            let mut workspace_guard = state.common.workspace_state.update();
            state.common.shell.write().set_theme(
                theme,
                &state.common.xdg_activation_state,
                &mut workspace_guard,
            );
        }

        if icon_theme_changed {
            cosmic::icon_theme::set_default(state.common.theme.cosmic().icon_theme.clone());
            state.common.update_xwayland_settings();
        }

        // WMDE: X11 programs follow the mode, the icon theme and the font through XSETTINGS.
        state.common.update_xwayland_theme_settings();
    }) {
        tracing::error!("{e}");
    };

    let ping_tx_clone = ping_tx.clone();
    let theme_watcher_mode = config_mode_helper.watch(move |_, _keys| {
        ping_tx_clone.ping();
    })?;
    let ping_tx_clone = ping_tx.clone();
    let theme_watcher_light = config_light_helper.watch(move |_, _keys| {
        ping_tx_clone.ping();
    })?;
    let theme_watcher_dark = config_dark_helper.watch(move |_, _keys| {
        ping_tx.ping();
    })?;

    std::mem::forget(theme_watcher_dark);
    std::mem::forget(theme_watcher_light);
    std::mem::forget(theme_watcher_mode);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::share_with_widgets;
    use cosmic::cosmic_theme::{FontConfig, Theme};
    use cosmic::iced::font::Family;
    use std::sync::Arc;

    fn theme_with_font(family: &str) -> cosmic::Theme {
        let mut theme = Theme::light_default();
        theme.font = FontConfig::new(family);
        cosmic::Theme::system(Arc::new(theme))
    }

    #[test]
    fn a_change_of_the_font_alone_is_a_change_of_the_theme() {
        // What the watcher compares before it hands the theme to the windows.
        assert_ne!(
            theme_with_font("Font A").theme_type,
            theme_with_font("Font B").theme_type
        );
        assert_eq!(
            theme_with_font("Font A").theme_type,
            theme_with_font("Font A").theme_type
        );
    }

    #[test]
    fn widgets_take_the_font_of_the_theme_and_follow_its_change() {
        for family in ["Font A", "Font B"] {
            share_with_widgets(&theme_with_font(family));
            // `default` is the body text, `semibold` the title of a window.
            assert_eq!(cosmic::font::default().family, Family::Name(family));
            assert_eq!(cosmic::font::semibold().family, Family::Name(family));
        }
    }
}
