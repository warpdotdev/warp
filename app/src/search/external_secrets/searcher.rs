use cloud_object_models::ExternalSecret;

use warp_search_core::mixer::SearchMixer;

pub type ExternalSecretSearchMixer = SearchMixer<ExternalSecretSearchItemAction>;

#[derive(Clone, Debug)]
pub enum ExternalSecretSearchItemAction {
    AcceptSecret(ExternalSecret),
}
