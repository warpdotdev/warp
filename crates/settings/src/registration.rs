//! Runtime support for wiring settings into the [`SettingsManager`].
//!
//! The registration body is generic over the group model and value type so
//! settings that share those types share one compiled instantiation, while
//! [`SettingCallbacks`] preserves setting-specific method resolution.

use anyhow::{Result, anyhow};
use serde::Serialize;
use serde::de::DeserializeOwned;
use settings_value::SettingsValue;
use warpui_core::{
    AddSingletonModel, Entity, GetSingletonModelHandle, ModelContext, ModelHandle, SingletonEntity,
    UpdateModel,
};

use crate::manager::{
    ClearFn, EqualsFn, IsSyncableFn, LoadFn, SettingsEvent, SettingsManager, UpdateFn,
};
use crate::{Setting, SupportedPlatforms, SyncToCloud};

type SubscribeFn = Box<dyn FnOnce(&mut ModelContext<SettingsManager>)>;

fn parse_json_value(serialized: &str) -> Option<serde_json::Value> {
    serde_json::from_str::<serde_json::Value>(serialized).ok()
}

fn parse_json_value_strict(serialized: &str) -> Result<serde_json::Value> {
    Ok(serde_json::from_str::<serde_json::Value>(serialized)?)
}

fn parse_strict_error(storage_key: &'static str) -> anyhow::Error {
    anyhow!("Failed to parse value for {storage_key}")
}

fn serialize_file_json(value: &serde_json::Value) -> String {
    serde_json::to_string(value).expect("default file value should serialize")
}

/// Parses a serialized setting value. Tries the settings-file representation
/// first (which handles snake_case enums and other file forms), then falls
/// back to plain serde for cloud sync values.
fn parse_value<V: SettingsValue + DeserializeOwned>(serialized: &str) -> Option<V> {
    parse_json_value(serialized)
        .and_then(|json_val| V::from_file_value(&json_val))
        .or_else(|| serde_json::from_str(serialized).ok())
}

/// Strict variant of [`parse_value`] for the equality callback. It propagates
/// JSON syntax errors, so validation can detect malformed stored values.
fn parse_value_strict<V: SettingsValue + DeserializeOwned>(
    serialized: &str,
    storage_key: &'static str,
) -> Result<V> {
    let json_val = parse_json_value_strict(serialized)?;
    V::from_file_value(&json_val)
        .or_else(|| serde_json::from_str(serialized).ok())
        .ok_or_else(|| parse_strict_error(storage_key))
}

/// Serializes a default value in its stored form and in its settings-file form.
fn serialize_default<V: Serialize + SettingsValue>(default: &V) -> (String, String) {
    let serialized = serde_json::to_string(default).expect("default should serialize");
    let file_serialized = serialize_file_json(&default.to_file_value());
    (serialized, file_serialized)
}

/// Compares two serialized values of the given setting for semantic equality.
fn equals_serialized<S: Setting>(left: &str, right: &str) -> Result<bool> {
    let left_setting = S::new(Some(parse_value_strict::<S::Value>(
        left,
        S::storage_key(),
    )?));
    let right_setting = S::new(Some(parse_value_strict::<S::Value>(
        right,
        S::storage_key(),
    )?));
    Ok(left_setting.value() == right_setting.value())
}

/// Typed operations on one setting within its group model.
///
/// The `register_settings_events!` macro constructs this struct at its
/// expansion site, with the concrete group and setting types. This keeps
/// method resolution local to the concrete setting, so an inherent method
/// (for example `current_value_is_syncable`) can shadow the [`Setting`] trait
/// default.
pub struct SettingCallbacks<G: Entity, V> {
    /// Applies an updated value with `set_value`, or with
    /// `set_value_from_cloud_sync` when the second argument is true.
    pub apply_set: fn(&mut G, V, bool, &mut ModelContext<G>) -> Result<()>,
    /// Clears the setting from local storage when its value is syncable on
    /// the current platform.
    pub apply_clear: fn(&mut G, &mut ModelContext<G>) -> Result<()>,
    /// Loads a value into memory with `load_value`; the second argument is
    /// whether the value was explicitly set.
    pub apply_load: fn(&mut G, V, bool, &mut ModelContext<G>) -> Result<()>,
    /// Reports whether the setting's current value should sync to the cloud.
    pub current_value_is_syncable: fn(&G) -> bool,
}

impl<G: Entity, V> Clone for SettingCallbacks<G, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<G: Entity, V> Copy for SettingCallbacks<G, V> {}

/// The per-setting values that [`register_setting_events`] gathers from the
/// [`Setting`] trait before it hands off to the shared registration body.
struct SettingMetadata {
    storage_key: &'static str,
    sync_to_cloud: SyncToCloud,
    supported_platforms: SupportedPlatforms,
    serialized_default_value: String,
    file_serialized_default_value: String,
    hierarchy: Option<&'static str>,
    toml_key: &'static str,
    max_table_depth: Option<u32>,
    is_private: bool,
}

/// Registers listeners for settings events that get piped through the
/// [`SettingsManager`]. These events allow anyone to listen to settings
/// changes based on storage key rather than individual settings models.
///
/// This function gathers the per-setting metadata and then delegates to a
/// body that is generic over only the group and value types, which keeps the
/// per-setting compiled code small.
pub fn register_setting_events<S, C>(
    settings_group: ModelHandle<S::Group>,
    callbacks: SettingCallbacks<S::Group, S::Value>,
    ctx: &mut C,
) where
    S: Setting + 'static,
    <S::Group as Entity>::Event: 'static,
    C: GetSingletonModelHandle + AddSingletonModel + UpdateModel,
{
    let (serialized_default_value, file_serialized_default_value) =
        serialize_default(&S::default_value());
    register_setting_events_impl(
        settings_group,
        SettingMetadata {
            storage_key: S::storage_key(),
            sync_to_cloud: S::sync_to_cloud(),
            supported_platforms: S::supported_platforms(),
            serialized_default_value,
            file_serialized_default_value,
            hierarchy: S::hierarchy(),
            toml_key: S::toml_key(),
            max_table_depth: S::max_table_depth(),
            is_private: S::is_private(),
        },
        callbacks,
        equals_serialized::<S>,
        ctx,
    );
}

fn emit_local_preferences_updated(
    storage_key: &'static str,
    sync_to_cloud: SyncToCloud,
    ctx: &mut ModelContext<SettingsManager>,
) {
    ctx.emit(SettingsEvent::LocalPreferencesUpdated {
        storage_key: storage_key.to_string(),
        sync_to_cloud,
    });
}

fn parse_update_error(storage_key: &'static str) -> anyhow::Error {
    anyhow!("Failed to parse updated value for setting {storage_key}: Not updating")
}

fn parse_load_error(storage_key: &'static str) -> anyhow::Error {
    anyhow!("Failed to parse loaded value for setting {storage_key}: Not loading")
}

fn build_group_callbacks<G>(
    settings_group: ModelHandle<G>,
    storage_key: &'static str,
    sync_to_cloud: SyncToCloud,
    apply_clear: fn(&mut G, &mut ModelContext<G>) -> Result<()>,
    current_value_is_syncable: fn(&G) -> bool,
) -> (SubscribeFn, ClearFn, IsSyncableFn)
where
    G: Entity,
    G::Event: 'static,
{
    let settings_group_reset = settings_group.clone();
    let settings_group_is_syncable = settings_group.clone();
    let subscribe: SubscribeFn = Box::new(move |ctx| {
        ctx.subscribe_to_model(&settings_group, move |_manager, _, _, ctx| {
            emit_local_preferences_updated(storage_key, sync_to_cloud, ctx);
        });
    });
    let clear_fn: ClearFn = Box::new(move |ctx| settings_group_reset.update(ctx, apply_clear));
    let is_syncable_fn: IsSyncableFn =
        Box::new(move |ctx| current_value_is_syncable(settings_group_is_syncable.as_ref(ctx)));
    (subscribe, clear_fn, is_syncable_fn)
}

fn build_value_callbacks<G, V>(
    settings_group: ModelHandle<G>,
    storage_key: &'static str,
    apply_set: fn(&mut G, V, bool, &mut ModelContext<G>) -> Result<()>,
    apply_load: fn(&mut G, V, bool, &mut ModelContext<G>) -> Result<()>,
) -> (UpdateFn, LoadFn)
where
    G: Entity,
    V: SettingsValue + DeserializeOwned + 'static,
{
    let settings_group_load = settings_group.clone();
    let update_fn: UpdateFn = Box::new(move |value, from_cloud_sync, ctx| {
        let Some(value) = parse_value::<V>(&value) else {
            return Err(parse_update_error(storage_key));
        };
        settings_group.update(ctx, |settings_group, ctx| {
            apply_set(settings_group, value, from_cloud_sync, ctx)
        })
    });
    let load_fn: LoadFn = Box::new(move |value, explicitly_set, ctx| {
        let Some(value) = parse_value::<V>(&value) else {
            return Err(parse_load_error(storage_key));
        };
        settings_group_load.update(ctx, |settings_group, ctx| {
            apply_load(settings_group, value, explicitly_set, ctx)
        })
    });
    (update_fn, load_fn)
}

#[allow(clippy::too_many_arguments)]
fn finish_register_setting<C>(
    metadata: SettingMetadata,
    subscribe: SubscribeFn,
    update_fn: UpdateFn,
    clear_fn: ClearFn,
    load_fn: LoadFn,
    equals_fn: EqualsFn,
    is_syncable_fn: IsSyncableFn,
    ctx: &mut C,
) where
    C: GetSingletonModelHandle + AddSingletonModel + UpdateModel,
{
    SettingsManager::handle(ctx).update(ctx, |manager, ctx| {
        subscribe(ctx);
        manager.register_setting(
            metadata.storage_key,
            metadata.sync_to_cloud,
            metadata.supported_platforms,
            metadata.serialized_default_value,
            metadata.file_serialized_default_value,
            metadata.hierarchy,
            metadata.toml_key,
            metadata.max_table_depth,
            metadata.is_private,
            update_fn,
            clear_fn,
            load_fn,
            equals_fn,
            is_syncable_fn,
        );
    });
}

/// The shared registration body. Generic only over the group model, the
/// value type, and the context, so settings that share those types share one
/// compiled instantiation.
fn register_setting_events_impl<G, V, C>(
    settings_group: ModelHandle<G>,
    metadata: SettingMetadata,
    callbacks: SettingCallbacks<G, V>,
    equals: fn(&str, &str) -> Result<bool>,
    ctx: &mut C,
) where
    G: Entity,
    G::Event: 'static,
    V: SettingsValue + DeserializeOwned + 'static,
    C: GetSingletonModelHandle + AddSingletonModel + UpdateModel,
{
    let (subscribe, clear_fn, is_syncable_fn) = build_group_callbacks(
        settings_group.clone(),
        metadata.storage_key,
        metadata.sync_to_cloud,
        callbacks.apply_clear,
        callbacks.current_value_is_syncable,
    );
    let (update_fn, load_fn) = build_value_callbacks(
        settings_group,
        metadata.storage_key,
        callbacks.apply_set,
        callbacks.apply_load,
    );
    finish_register_setting(
        metadata,
        subscribe,
        update_fn,
        clear_fn,
        load_fn,
        Box::new(equals),
        is_syncable_fn,
        ctx,
    );
}
