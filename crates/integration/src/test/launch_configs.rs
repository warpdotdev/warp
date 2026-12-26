use std::path::PathBuf;
use std::time::Duration;

use regex::Regex;
use settings::Setting;
use warp::integration_testing::pane_group::assert_focused_pane_index;
use warp::integration_testing::settings::set_window_custom_size;
use warp::integration_testing::step::new_step_with_default_assertions;
use warp::integration_testing::terminal::util::ExpectedExitStatus;
use warp::integration_testing::terminal::{
    execute_command_for_single_terminal_in_tab, validate_block_output,
    wait_until_bootstrapped_pane, wait_until_bootstrapped_single_pane_for_tab,
};
use warp::integration_testing::type_getters::get_launch_config_ui_location;
use warp::integration_testing::view_getters::workspace_view;
use warp::integration_testing::window::assert_num_windows_open;
use warp::integration_testing::workspace::{assert_focused_tab_index, assert_tab_count};
use warp::integration_testing::{self};
use warp::search::command_palette::launch_config;
use warp::tab_configs::TabConfig;
use warp::terminal::session_settings::{
    SessionSettings, WorkingDirectoryConfig, WorkingDirectoryMode, WorkingDirectoryPerSourceConfig,
};
use warp::workspace::{NEW_TAB_BUTTON_POSITION_ID, WorkspaceAction};
use warp_features::FeatureFlag;
use warp_search_core::data_source::Query;
use warp_search_core::mixer::SyncDataSource;
use warpui_core::integration::{AssertionOutcome, TestStep};
use warpui_core::{ModelHandle, SingletonEntity, async_assert};

use super::{TEST_ONLY_ASSETS, assert_approx_eq, new_builder};
use crate::Builder;

/// Adds a launch config to the mocked out warp config directory and verifies that
/// the launch config appears in the launch config palette.
pub fn test_add_launch_config_to_warp_config() -> Builder {
    new_builder()
        .with_setup(move |utils| {
            utils.set_env("WARP_CONFIG_WATCHER_DELAY_MS", Some((10).to_string()));

            std::fs::create_dir_all(integration_testing::launch_configs::launch_configs_dir())
                .expect("Should be able to create launch configs dir");
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            TestStep::new("Launch config palette should be empty").add_named_assertion(
                "Launch config palette should be empty",
                |app, _| {
                    let launch_config_data_source: ModelHandle<launch_config::DataSource> = app
                        .models_of_type()
                        .first()
                        .expect("launch config must exist")
                        .clone();
                    launch_config_data_source.read(app, |palette, app| {
                        // Note that this can be a synchronous assertion because unlike the next test step,
                        // we don't have concurrency with a WarpConfig watcher thread
                        assert_eq!(
                            palette.run_query(&Query::from(""), app).unwrap().len(),
                            0,
                            "There should not be any launch configs in the palette"
                        );
                    });
                    AssertionOutcome::Success
                },
            ),
        )
        .with_step(
            TestStep::new("Write a new launch config")
                .with_setup(|_utils| {
                    integration_testing::create_file_from_assets(
                        TEST_ONLY_ASSETS,
                        "test_launch_config.yaml",
                        &integration_testing::launch_configs::launch_configs_dir()
                            .join("test_launch_config.yaml"),
                    );
                })
                .add_named_assertion(
                    "The added launch config should be in the palette",
                    |app, _| {
                        let launch_config_data_source: ModelHandle<launch_config::DataSource> = app
                            .models_of_type()
                            .first()
                            .expect("launch config must exist")
                            .clone();
                        let num_configs = launch_config_data_source.read(app, |palette, ctx| {
                            palette.run_query(&Query::from(""), ctx).unwrap().len()
                        });
                        async_assert!(
                            num_configs == 1,
                            "Expected to find one launch config, instead found {}",
                            num_configs
                        )
                    },
                ),
        )
}

pub fn test_with_launch_config() -> Builder {
    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Assert we have only 1 window open at start")
            .add_assertion(assert_num_windows_open(1)),
        )
        .with_step(
            new_step_with_default_assertions("Opening a configuration template").with_action(
                move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config:
                                warp::launch_configs::launch_config::make_mock_single_window_launch_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: false,
                        },
                    );
                },
            ),
        )
        .with_step(
            new_step_with_default_assertions("Assert the new window matches template")
                .add_named_assertion("Created a new window", move |app, _| {
                    assert_eq!(app.window_ids().len(), 2);
                    AssertionOutcome::Success
                })
                .add_assertion(assert_tab_count(2))
                .add_named_assertion("Validate first tab", move |app, window_id| {
                    validate_block_output("test_command", 0, 0, window_id, app)
                })
                .add_named_assertion("Validate second tab", move |app, window_id| {
                    validate_block_output("test_command_on_another_tab", 1, 0, window_id, app)
                }),
        )
}

pub fn test_tab_config_uses_new_tab_working_directory() -> Builder {
    let working_directory_config = WorkingDirectoryConfig {
        advanced_mode: true,
        split_pane: WorkingDirectoryPerSourceConfig {
            mode: WorkingDirectoryMode::HomeDir,
            ..Default::default()
        },
        ..Default::default()
    };
    let config: TabConfig = serde_json::from_value(serde_json::json!({
        "name": "Working directory test",
        "panes": [
            {
                "id": "root",
                "split": "vertical",
                "children": ["inherited", "explicit"]
            },
            {
                "id": "inherited",
                "type": "terminal",
                "commands": ["pwd"]
            },
            {
                "id": "explicit",
                "type": "terminal",
                "directory": "~/tab-config-explicit",
                "commands": ["pwd"]
            }
        ]
    }))
    .expect("valid tab config");
    let inherited = Regex::new(r"(?m)[\\/]tab-config-inherited$").expect("valid path regex");
    let explicit = Regex::new(r"(?m)[\\/]tab-config-explicit$").expect("valid path regex");

    new_builder()
        .with_setup(|utils| {
            std::fs::create_dir(utils.test_dir().join("tab-config-inherited"))
                .expect("create inherited directory");
            std::fs::create_dir(utils.test_dir().join("tab-config-explicit"))
                .expect("create explicit directory");
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(execute_command_for_single_terminal_in_tab(
            0,
            "cd ~/tab-config-inherited".to_owned(),
            ExpectedExitStatus::Success,
            (),
        ))
        .with_step(
            TestStep::new("Open the tab config")
                .with_action(move |app, window_id, _| {
                    SessionSettings::handle(app).update(app, |settings, ctx| {
                        settings
                            .working_directory_config
                            .set_value(working_directory_config.clone(), ctx)
                            .expect("set working directory preference");
                    });
                    let workspace = workspace_view(app, window_id);
                    app.dispatch_typed_action(
                        window_id,
                        &[workspace.id()],
                        &WorkspaceAction::SelectTabConfig(config.clone()),
                    );
                })
                .add_assertion(assert_tab_count(2)),
        )
        .with_step(wait_until_bootstrapped_pane(1, 0))
        .with_step(wait_until_bootstrapped_pane(1, 1))
        .with_step(
            TestStep::new("Check the pane working directories")
                .add_named_assertion(
                    "The first pane inherits the active directory",
                    move |app, window_id| validate_block_output(&inherited, 1, 0, window_id, app),
                )
                .add_named_assertion(
                    "The second pane uses its explicit directory",
                    move |app, window_id| validate_block_output(&explicit, 1, 1, window_id, app),
                ),
        )
}

// TODO(CORE-2300): Once we remove FeatureFlag::ShellSelector, we should remove this test.
pub fn test_open_launch_config_from_add_tab_menu_legacy() -> Builder {
    new_builder()
        .set_should_run_test(|| !FeatureFlag::ShellSelector.is_enabled())
        .with_setup(move |utils| {
            utils.set_env("WARP_CONFIG_WATCHER_DELAY_MS", Some((10).to_string()));

            // Write a new launch config file. Launch config is named "Launch Config"
            let dir = integration_testing::launch_configs::launch_configs_dir();
            std::fs::create_dir_all(&dir).expect("Should be able to create launch configs dir");
            integration_testing::create_file_from_assets(
                TEST_ONLY_ASSETS,
                "test_launch_config.yaml",
                &dir.join("test_launch_config.yaml"),
            );
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Right click on new tab button")
                .with_right_click_on_saved_position(NEW_TAB_BUTTON_POSITION_ID),
        )
        .with_step(
            new_step_with_default_assertions("Press Launch Config menu item")
                // Since we only have one launch config, it should be the third menu item and the
                // second one is disabled.
                .with_keystrokes(&["down", "down", "enter"]),
        )
        .with_step(
            new_step_with_default_assertions("Assert that three new windows are created")
                .add_assertion(assert_num_windows_open(4)),
        )
}

pub fn test_launch_config_single_child_branch() -> Builder {
    use warp::launch_configs::launch_config::{
        LaunchConfig, PaneMode, PaneTemplateType, SplitDirection, TabTemplate, WindowTemplate,
    };
    use warpui_core::actions::StandardAction;

    /// Create a launch config that has a branch with a single child
    fn create_launch_config() -> LaunchConfig {
        LaunchConfig {
            name: "Mocked config".to_owned(),
            active_window_index: Some(0),
            windows: vec![WindowTemplate {
                tab_groups: vec![],
                active_tab_index: Some(0),
                tabs: vec![TabTemplate {
                    group: None,
                    title: Some("First tab".to_owned()),
                    layout: PaneTemplateType::PaneBranchTemplate {
                        split_direction: SplitDirection::Horizontal,
                        panes: vec![PaneTemplateType::PaneTemplate {
                            is_focused: Some(true),
                            cwd: PathBuf::from("/some/path"),
                            commands: Vec::new(),
                            pane_mode: PaneMode::Terminal,
                            shell: None,
                        }],
                    },
                    commands: Vec::new(),
                    color: None,
                }],
            }],
        }
    }

    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Opening a launch config with single child branch")
                .with_action(move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config: create_launch_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: false,
                        },
                    );
                }),
        )
        .with_step(
            new_step_with_default_assertions("Close the open pane with standard action")
                .add_assertion(|app, window_id| {
                    app.dispatch_standard_action(window_id, StandardAction::Close);

                    // If we get here without panicking, then we are successful
                    AssertionOutcome::Success
                }),
        )
}

pub fn test_open_launch_config_with_custom_size() -> Builder {
    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Assert we only have 1 window open at start")
            .add_assertion(assert_num_windows_open(1)),
        )
        .with_step(set_window_custom_size(40, 20))
        .with_step(
            new_step_with_default_assertions("Open a launch configuration").with_action(
                move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config:
                                warp::launch_configs::launch_config::make_mock_single_window_launch_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: false,
                        },
                    )
                },
            ),
        )
        .with_step(
            new_step_with_default_assertions("Assert the new window uses the custom size")
                .add_named_assertion("Validate window size", move |app, window_id| {
                    let size = app
                        .window_bounds(&window_id)
                        .expect("Window should exist")
                        .size();
                    // This doesn't correspond clearly to the given rows and columns due to line
                    // height and padding. There's also some platform-specific variance and room
                    // for floating-point error.
                    assert_approx_eq!(f32, size.x(), 192., epsilon = 2.);
                    assert_approx_eq!(f32, size.y(), 644., epsilon = 2.);
                    AssertionOutcome::Success
                }),
        )
}

pub fn test_open_launch_config_in_active_window() -> Builder {
    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Assert we only have 1 window, 1 tab open at start")
                .add_assertion(assert_num_windows_open(1))
                .add_assertion(assert_tab_count(1))
        )
        .with_step(
            new_step_with_default_assertions("Open a launch configuration").with_action(
                move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config:
                                warp::launch_configs::launch_config::make_mock_single_window_launch_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: true,
                        },
                    )
                },
            )
            // Add a post-step pause so that we can make sure any windows were opened
            // in time, if they were going to be.
            .set_post_step_pause(Duration::from_secs(1))
        )
        .with_step(
            new_step_with_default_assertions("Assert we only have 1 window, 3 tabs (1 old, 2 new) after launching")
                .add_assertion(assert_num_windows_open(1))
                .add_assertion(assert_tab_count(3))
        )
}

pub fn test_with_launch_config_with_active_tab_index() -> Builder {
    use warp::launch_configs::launch_config::{
        LaunchConfig, PaneMode, PaneTemplateType, SplitDirection, TabTemplate, WindowTemplate,
    };

    fn create_launch_config() -> LaunchConfig {
        LaunchConfig {
            name: "Mocked config".to_owned(),
            active_window_index: Some(0),
            windows: vec![WindowTemplate {
                tab_groups: vec![],
                active_tab_index: Some(1),
                tabs: vec![
                    TabTemplate {
                        group: None,
                        title: None,
                        layout: PaneTemplateType::PaneBranchTemplate {
                            split_direction: SplitDirection::Horizontal,
                            panes: vec![PaneTemplateType::PaneTemplate {
                                is_focused: Some(true),
                                cwd: PathBuf::from("/some/path"),
                                commands: Vec::new(),
                                pane_mode: PaneMode::Terminal,
                                shell: None,
                            }],
                        },
                        commands: Vec::new(),
                        color: None,
                    };
                    3
                ],
            }],
        }
    }

    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Assert we have only 1 window open at start")
                .add_assertion(assert_num_windows_open(1)),
        )
        .with_step(
            new_step_with_default_assertions("Opening a configuration template").with_action(
                move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config: create_launch_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: false,
                        },
                    );
                },
            ),
        )
        .with_step(
            new_step_with_default_assertions("Assert the new window matches template")
                .add_assertion(assert_tab_count(3))
                .add_assertion(assert_focused_tab_index(1)),
        )
}

pub fn test_with_launch_config_with_active_pane() -> Builder {
    use warp::launch_configs::launch_config::{
        LaunchConfig, PaneMode, PaneTemplateType, SplitDirection, TabTemplate, WindowTemplate,
    };

    fn create_launch_config() -> LaunchConfig {
        LaunchConfig {
            name: "Mocked config".to_owned(),
            active_window_index: Some(0),
            windows: vec![WindowTemplate {
                tab_groups: vec![],
                active_tab_index: Some(0),
                tabs: vec![TabTemplate {
                    group: None,
                    title: None,
                    layout: PaneTemplateType::PaneBranchTemplate {
                        split_direction: SplitDirection::Horizontal,
                        panes: vec![
                            PaneTemplateType::PaneTemplate {
                                is_focused: Some(false),
                                cwd: PathBuf::from("/some/path"),
                                commands: Vec::new(),
                                pane_mode: PaneMode::Terminal,
                                shell: None,
                            },
                            PaneTemplateType::PaneBranchTemplate {
                                split_direction: SplitDirection::Vertical,
                                panes: vec![
                                    PaneTemplateType::PaneTemplate {
                                        is_focused: Some(false),
                                        cwd: PathBuf::from("/some/path"),
                                        commands: Vec::new(),
                                        pane_mode: PaneMode::Terminal,
                                        shell: None,
                                    },
                                    PaneTemplateType::PaneTemplate {
                                        is_focused: Some(true),
                                        cwd: PathBuf::from("/some/path"),
                                        commands: Vec::new(),
                                        pane_mode: PaneMode::Terminal,
                                        shell: None,
                                    },
                                ],
                            },
                        ],
                    },
                    commands: Vec::new(),
                    color: None,
                }],
            }],
        }
    }

    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Assert we have only 1 window open at start")
                .add_assertion(assert_num_windows_open(1)),
        )
        .with_step(
            new_step_with_default_assertions("Opening a configuration template").with_action(
                move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config: create_launch_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: false,
                        },
                    );
                },
            ),
        )
        .with_step(
            new_step_with_default_assertions("Assert the bottom right pane is selected")
                .add_assertion(assert_tab_count(1))
                .add_assertion(assert_focused_tab_index(0))
                .add_assertion(assert_focused_pane_index(0, 2)),
        )
}

pub fn test_with_launch_config_with_no_active_pane() -> Builder {
    use warp::launch_configs::launch_config::{
        LaunchConfig, PaneMode, PaneTemplateType, SplitDirection, TabTemplate, WindowTemplate,
    };

    fn create_launch_config() -> LaunchConfig {
        LaunchConfig {
            name: "Mocked config".to_owned(),
            active_window_index: Some(0),
            windows: vec![WindowTemplate {
                tab_groups: vec![],
                active_tab_index: Some(0),
                tabs: vec![TabTemplate {
                    group: None,
                    title: None,
                    layout: PaneTemplateType::PaneBranchTemplate {
                        split_direction: SplitDirection::Horizontal,
                        panes: vec![
                            PaneTemplateType::PaneTemplate {
                                is_focused: Some(false),
                                cwd: PathBuf::from("/some/path"),
                                commands: Vec::new(),
                                pane_mode: PaneMode::Terminal,
                                shell: None,
                            },
                            PaneTemplateType::PaneBranchTemplate {
                                split_direction: SplitDirection::Vertical,
                                panes: vec![
                                    PaneTemplateType::PaneTemplate {
                                        is_focused: Some(false),
                                        cwd: PathBuf::from("/some/path"),
                                        commands: Vec::new(),
                                        pane_mode: PaneMode::Terminal,
                                        shell: None,
                                    },
                                    PaneTemplateType::PaneTemplate {
                                        is_focused: Some(false),
                                        cwd: PathBuf::from("/some/path"),
                                        commands: Vec::new(),
                                        pane_mode: PaneMode::Terminal,
                                        shell: None,
                                    },
                                ],
                            },
                        ],
                    },
                    commands: Vec::new(),
                    color: None,
                }],
            }],
        }
    }

    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Assert we have only 1 window open at start")
                .add_assertion(assert_num_windows_open(1)),
        )
        .with_step(
            new_step_with_default_assertions("Opening a configuration template").with_action(
                move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config: create_launch_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: false,
                        },
                    );
                },
            ),
        )
        .with_step(
            new_step_with_default_assertions("Assert the leftmost/topmost pane is focused")
                .add_assertion(assert_tab_count(1))
                .add_assertion(assert_focused_tab_index(0))
                .add_assertion(assert_focused_pane_index(0, 0)),
        )
}

/// Opening a launch config that carries tab groups should rebuild those groups
/// in the new window: names and colors restored, each tab back in the group it
/// was saved under.
///
/// The config here also hand-writes two shapes a live window can never produce:
///
/// - group "Backend" on both sides of an ungrouped tab. The tab bar renders
///   each *contiguous* run as one container, so restore keeps the first run and
///   returns the straggler ungrouped rather than drawing two containers that
///   share an id.
/// - group "Orphan", which no tab joins. Restore must not put it in workspace
///   state, where nothing could reach it.
pub fn test_launch_config_restores_tab_groups() -> Builder {
    use warp::integration_testing::workspace::assert_tab_groups;
    use warp::launch_configs::launch_config::{
        LaunchConfig, PaneMode, PaneTemplateType, TabGroupTemplate, TabTemplate, WindowTemplate,
    };
    use warp_core::ui::theme::AnsiColorIdentifier;

    FeatureFlag::GroupedTabs.set_enabled(true);

    fn tab(title: &str, group: Option<usize>) -> TabTemplate {
        TabTemplate {
            group,
            title: Some(title.to_owned()),
            layout: PaneTemplateType::PaneTemplate {
                is_focused: Some(true),
                cwd: PathBuf::from("/some/path"),
                commands: Vec::new(),
                pane_mode: PaneMode::Terminal,
                shell: None,
            },
            commands: Vec::new(),
            color: None,
        }
    }

    fn create_launch_config() -> LaunchConfig {
        LaunchConfig {
            name: "Mocked config".to_owned(),
            active_window_index: Some(0),
            windows: vec![WindowTemplate {
                tab_groups: vec![
                    TabGroupTemplate {
                        name: Some("Backend".to_owned()),
                        color: Some(AnsiColorIdentifier::Blue),
                        collapsed: false,
                        pinned: false,
                    },
                    TabGroupTemplate {
                        name: Some("Frontend".to_owned()),
                        color: None,
                        collapsed: false,
                        pinned: false,
                    },
                    TabGroupTemplate {
                        name: Some("Orphan".to_owned()),
                        color: Some(AnsiColorIdentifier::Red),
                        collapsed: false,
                        pinned: false,
                    },
                ],
                active_tab_index: Some(0),
                tabs: vec![
                    tab("api", Some(0)),
                    tab("worker", Some(0)),
                    tab("scratch", None),
                    tab("stray", Some(0)),
                    tab("web", Some(1)),
                ],
            }],
        }
    }

    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Assert we have only 1 window open at start")
                .add_assertion(assert_num_windows_open(1)),
        )
        .with_step(
            new_step_with_default_assertions("Open a launch config carrying tab groups")
                .with_action(move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config: create_launch_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: false,
                        },
                    );
                }),
        )
        .with_step(
            new_step_with_default_assertions("Assert the groups came back with their tabs")
                .add_assertion(assert_tab_count(5))
                .add_assertion(assert_tab_groups(
                    // "stray" asked for "Backend" again after an ungrouped tab,
                    // so it restores ungrouped.
                    vec![Some(0), Some(0), None, None, Some(1)],
                    // "Orphan" is absent: assert_tab_groups requires the
                    // workspace to hold exactly these, so a memberless group
                    // left behind would fail here.
                    vec![
                        (Some("Backend"), Some(AnsiColorIdentifier::Blue)),
                        (Some("Frontend"), None),
                    ],
                )),
        )
}

/// Opening a grouped launch config into the *active* window must put the groups
/// on the tabs it just created.
///
/// `NewTabPlacement` defaults to `AfterCurrentTab`, so restored tabs are only
/// appended when the active tab happens to be the last one. Here the window
/// already holds two ungrouped tabs with the first one active, so every
/// restored tab is inserted ahead of the trailing tab and the old
/// `start_index + tab_index` arithmetic landed one slot late -- grouping a
/// pre-existing tab and leaving a restored one out.
pub fn test_launch_config_restores_tab_groups_into_active_window() -> Builder {
    use warp::integration_testing::workspace::assert_tab_groups;
    use warp::launch_configs::launch_config::{
        LaunchConfig, PaneMode, PaneTemplateType, TabGroupTemplate, TabTemplate, WindowTemplate,
    };
    use warp_core::ui::theme::AnsiColorIdentifier;

    FeatureFlag::GroupedTabs.set_enabled(true);

    fn tab(title: &str, group: Option<usize>) -> TabTemplate {
        TabTemplate {
            group,
            title: Some(title.to_owned()),
            layout: PaneTemplateType::PaneTemplate {
                is_focused: Some(true),
                cwd: PathBuf::from("/some/path"),
                commands: Vec::new(),
                pane_mode: PaneMode::Terminal,
                shell: None,
            },
            commands: Vec::new(),
            color: None,
        }
    }

    /// Two ungrouped tabs, opened into a new window, first one left active.
    fn ungrouped_config() -> LaunchConfig {
        LaunchConfig {
            name: "Plain config".to_owned(),
            active_window_index: Some(0),
            windows: vec![WindowTemplate {
                tab_groups: vec![],
                active_tab_index: Some(0),
                tabs: vec![tab("first", None), tab("last", None)],
            }],
        }
    }

    fn grouped_config() -> LaunchConfig {
        LaunchConfig {
            name: "Grouped config".to_owned(),
            active_window_index: Some(0),
            windows: vec![WindowTemplate {
                tab_groups: vec![
                    TabGroupTemplate {
                        name: Some("Backend".to_owned()),
                        color: Some(AnsiColorIdentifier::Blue),
                        collapsed: false,
                        pinned: false,
                    },
                    TabGroupTemplate {
                        name: Some("Frontend".to_owned()),
                        color: None,
                        collapsed: false,
                        pinned: false,
                    },
                ],
                active_tab_index: Some(0),
                tabs: vec![
                    tab("api", Some(0)),
                    tab("worker", Some(0)),
                    tab("web", Some(1)),
                ],
            }],
        }
    }

    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Open two ungrouped tabs in a new window")
                .with_action(move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config: ungrouped_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: false,
                        },
                    );
                }),
        )
        .with_step(
            new_step_with_default_assertions("Assert the first of the two tabs is active")
                .add_assertion(assert_tab_count(2))
                .add_assertion(assert_focused_tab_index(0)),
        )
        .with_step(
            new_step_with_default_assertions("Open a grouped launch config into that window")
                .with_action(move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config: grouped_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: true,
                        },
                    );
                })
                .set_post_step_pause(Duration::from_secs(1)),
        )
        .with_step(
            new_step_with_default_assertions("Assert the groups landed on the restored tabs")
                .add_assertion(assert_tab_count(5))
                .add_assertion(assert_tab_groups(
                    // "first", then the three restored tabs inserted after it,
                    // then the pre-existing "last" tab -- still ungrouped.
                    vec![None, Some(0), Some(0), Some(1), None],
                    vec![
                        (Some("Backend"), Some(AnsiColorIdentifier::Blue)),
                        (Some("Frontend"), None),
                    ],
                )),
        )
}

/// A launch config whose group is pinned must restore that group into the
/// pinned prefix of the tab bar.
///
/// Restored tabs are inserted while still ungrouped, so `NewTabPlacement` puts
/// them wherever the active tab points; the `group_id` assignment that follows
/// is what makes them effectively pinned. Opening such a config into a window
/// that already holds unpinned tabs therefore used to leave the pinned group
/// stranded in the middle of the list, which no other code path can produce.
pub fn test_launch_config_restores_pinned_tab_group_into_pinned_prefix() -> Builder {
    use warp::integration_testing::workspace::assert_tab_groups;
    use warp::launch_configs::launch_config::{
        LaunchConfig, PaneMode, PaneTemplateType, TabGroupTemplate, TabTemplate, WindowTemplate,
    };
    use warp_core::ui::theme::AnsiColorIdentifier;

    FeatureFlag::GroupedTabs.set_enabled(true);
    FeatureFlag::PinnedTabs.set_enabled(true);

    fn tab(title: &str, group: Option<usize>) -> TabTemplate {
        TabTemplate {
            group,
            title: Some(title.to_owned()),
            layout: PaneTemplateType::PaneTemplate {
                is_focused: Some(true),
                cwd: PathBuf::from("/some/path"),
                commands: Vec::new(),
                pane_mode: PaneMode::Terminal,
                shell: None,
            },
            commands: Vec::new(),
            color: None,
        }
    }

    /// Two ungrouped tabs, opened into a new window, first one left active.
    fn ungrouped_config() -> LaunchConfig {
        LaunchConfig {
            name: "Plain config".to_owned(),
            active_window_index: Some(0),
            windows: vec![WindowTemplate {
                tab_groups: vec![],
                active_tab_index: Some(0),
                tabs: vec![tab("first", None), tab("last", None)],
            }],
        }
    }

    /// "Backend" is pinned, "Frontend" is not.
    fn pinned_group_config() -> LaunchConfig {
        LaunchConfig {
            name: "Pinned config".to_owned(),
            active_window_index: Some(0),
            windows: vec![WindowTemplate {
                tab_groups: vec![
                    TabGroupTemplate {
                        name: Some("Backend".to_owned()),
                        color: Some(AnsiColorIdentifier::Blue),
                        collapsed: false,
                        pinned: true,
                    },
                    TabGroupTemplate {
                        name: Some("Frontend".to_owned()),
                        color: None,
                        collapsed: false,
                        pinned: false,
                    },
                ],
                active_tab_index: Some(0),
                tabs: vec![
                    tab("api", Some(0)),
                    tab("worker", Some(0)),
                    tab("web", Some(1)),
                ],
            }],
        }
    }

    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Open two ungrouped tabs in a new window")
                .with_action(move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config: ungrouped_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: false,
                        },
                    );
                }),
        )
        .with_step(
            new_step_with_default_assertions("Assert the first of the two tabs is active")
                .add_assertion(assert_tab_count(2))
                .add_assertion(assert_focused_tab_index(0)),
        )
        .with_step(
            new_step_with_default_assertions("Open a pinned-group launch config into that window")
                .with_action(move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config: pinned_group_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: true,
                        },
                    );
                })
                .set_post_step_pause(Duration::from_secs(1)),
        )
        .with_step(
            new_step_with_default_assertions("Assert the pinned group leads the tab list")
                .add_assertion(assert_tab_count(5))
                .add_assertion(assert_tab_groups(
                    // Pinned "Backend" moved ahead of the pre-existing
                    // "first"; unpinned "Frontend" stayed where it was
                    // inserted. Without the move this reads
                    // [None, Some(0), Some(0), Some(1), None].
                    vec![Some(0), Some(0), None, Some(1), None],
                    vec![
                        (Some("Backend"), Some(AnsiColorIdentifier::Blue)),
                        (Some("Frontend"), None),
                    ],
                ))
                // The config's active tab is "api", which the move carried to
                // the front of the list.
                .add_assertion(assert_focused_tab_index(0)),
        )
}

/// Opening a launch config into a window whose active tab already belongs to a
/// group must not split that group.
///
/// `add_tab_with_pane_layout` inserts after the active tab and has the new tab
/// inherit its group so runs stay contiguous, but the restore path then
/// overwrites `group_id` from the config. That used to drop the restored block
/// inside the host group's run, leaving two runs of one id -- which
/// `tab_bar_slots` renders as two separate containers for the same group.
pub fn test_launch_config_restore_keeps_existing_group_contiguous() -> Builder {
    use warp::integration_testing::workspace::assert_tab_groups;
    use warp::launch_configs::launch_config::{
        LaunchConfig, PaneMode, PaneTemplateType, TabGroupTemplate, TabTemplate, WindowTemplate,
    };
    use warp_core::ui::theme::AnsiColorIdentifier;

    FeatureFlag::GroupedTabs.set_enabled(true);

    fn tab(title: &str, group: Option<usize>) -> TabTemplate {
        TabTemplate {
            group,
            title: Some(title.to_owned()),
            layout: PaneTemplateType::PaneTemplate {
                is_focused: Some(true),
                cwd: PathBuf::from("/some/path"),
                commands: Vec::new(),
                pane_mode: PaneMode::Terminal,
                shell: None,
            },
            commands: Vec::new(),
            color: None,
        }
    }

    /// One group holding both tabs, opened into a new window with the *first*
    /// member active -- so the insert below lands between the two members.
    fn grouped_config() -> LaunchConfig {
        LaunchConfig {
            name: "Grouped config".to_owned(),
            active_window_index: Some(0),
            windows: vec![WindowTemplate {
                tab_groups: vec![TabGroupTemplate {
                    name: Some("Existing".to_owned()),
                    color: Some(AnsiColorIdentifier::Green),
                    collapsed: false,
                    pinned: false,
                }],
                active_tab_index: Some(0),
                tabs: vec![tab("alpha", Some(0)), tab("beta", Some(0))],
            }],
        }
    }

    /// Two ungrouped tabs, to be opened into the window above.
    fn ungrouped_config() -> LaunchConfig {
        LaunchConfig {
            name: "Plain config".to_owned(),
            active_window_index: Some(0),
            windows: vec![WindowTemplate {
                tab_groups: vec![],
                active_tab_index: Some(0),
                tabs: vec![tab("first", None), tab("last", None)],
            }],
        }
    }

    new_builder()
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Open a grouped launch config in a new window")
                .with_action(move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config: grouped_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: false,
                        },
                    );
                }),
        )
        .with_step(
            new_step_with_default_assertions("Assert the group's first member is active")
                .add_assertion(assert_tab_count(2))
                .add_assertion(assert_focused_tab_index(0)),
        )
        .with_step(
            new_step_with_default_assertions("Open ungrouped tabs into that window")
                .with_action(move |app, _, _| {
                    app.dispatch_global_action(
                        "root_view:open_launch_config",
                        warp::root_view::OpenLaunchConfigArg {
                            launch_config: ungrouped_config(),
                            ui_location: get_launch_config_ui_location(),
                            open_in_active_window: true,
                        },
                    );
                })
                .set_post_step_pause(Duration::from_secs(1)),
        )
        .with_step(
            new_step_with_default_assertions("Assert the pre-existing group stayed in one run")
                .add_assertion(assert_tab_count(4))
                .add_assertion(assert_tab_groups(
                    // The restored block was re-anchored past "beta". Without
                    // the move this reads [Some(0), None, None, Some(0)] --
                    // one group id in two runs.
                    vec![Some(0), Some(0), None, None],
                    vec![(Some("Existing"), Some(AnsiColorIdentifier::Green))],
                ))
                // The config's active tab is "first", which the move carried
                // past the group.
                .add_assertion(assert_focused_tab_index(2)),
        )
}
