use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    time::Duration,
};

use anyhow::{Error, anyhow};
use cln_plugin::Plugin;
use cln_rpc::{
    ClnRpc,
    model::requests::{
        ListnodesRequest,
        ListpaysIndex,
        ListpaysRequest,
        ListpaysStatus,
        ListpeerchannelsRequest,
        WaitIndexname,
        WaitRequest,
        WaitSubsystem,
    },
    primitives::PublicKey,
};
use serde_json::json;
use tokio::{
    fs,
    time::{self, Instant},
};

use crate::{
    structs::{NO_ALIAS_SET, NODE_GOSSIP_MISS, PAGE_SIZE, PeerAvailability, PluginState},
    util::{is_active_state, make_rpc_path, set_bits},
};

#[allow(clippy::cast_precision_loss)]
pub async fn refresh_alias(plugin: Plugin<PluginState>) -> Result<u64, Error> {
    let now = Instant::now();
    log::info!("Starting alias map refresh");

    let rpc_path = make_rpc_path(&plugin);
    let mut rpc = ClnRpc::new(&rpc_path).await?;

    let listpeerchans = rpc
        .call_typed(&ListpeerchannelsRequest {
            id: None,
            short_channel_id: None,
            channel_id: None,
        })
        .await?
        .channels;
    let current_index = rpc
        .call_typed(&WaitRequest {
            indexname: WaitIndexname::UPDATED,
            subsystem: WaitSubsystem::SENDPAYS,
            nextvalue: 0,
        })
        .await?
        .updated;
    let listpays = match current_index {
        Some(idx) if idx > 0 => {
            rpc.call_typed(&ListpaysRequest {
                bolt11: None,
                index: Some(ListpaysIndex::UPDATED),
                limit: Some(u32::try_from(PAGE_SIZE)?),
                payment_hash: None,
                start: Some(idx.saturating_sub(PAGE_SIZE - 1).max(1)),
                status: Some(ListpaysStatus::COMPLETE),
            })
            .await?
            .pays
        }
        _ => Vec::new(),
    };

    let peer_ids: HashSet<PublicKey> = listpeerchans
        .iter()
        .map(|c| c.peer_id)
        .chain(listpays.iter().filter_map(|p| p.destination))
        .collect();

    let peer_count = peer_ids.len();

    let mut miss_count: usize = 0;
    let mut new_alias_map: BTreeMap<PublicKey, String> = BTreeMap::new();
    let mut new_node_features: HashMap<PublicKey, Vec<u16>> = HashMap::with_capacity(peer_count);

    for peer_id in peer_ids {
        let node_response = rpc
            .call_typed(&ListnodesRequest { id: Some(peer_id) })
            .await?
            .nodes;
        let (alias, features) = if let Some(node) = node_response.first() {
            let alias = match &node.alias {
                Some(a) => a,
                None => NO_ALIAS_SET,
            };
            let features = match &node.features {
                Some(f) => f,
                None => "",
            };
            (alias, features)
        } else {
            miss_count += 1;
            (NODE_GOSSIP_MISS, "")
        };

        let feature_bits = match set_bits(features) {
            Ok(f) => f,
            Err(e) => {
                log::info!("Error reading feature bits: {e}");
                Vec::new()
            }
        };
        log::debug!("got bitset for {peer_id}: {feature_bits:?}");
        new_node_features.insert(peer_id, feature_bits);
        new_alias_map.insert(peer_id, alias.to_owned());
    }

    *plugin.state().node_features.lock() = new_node_features;
    *plugin.state().alias_map.lock() = new_alias_map;

    let alias_refresh_freq = plugin.state().config.lock().refresh_alias;

    let next_sleep = compute_alias_refresh_sleep(peer_count, miss_count, alias_refresh_freq)?;

    log::info!(
        "Alias map refresh done in: {}ms. {} node aliases cached. {} nodes missing from gossip. \
        Next refresh in {}s",
        now.elapsed().as_millis(),
        peer_count - miss_count,
        miss_count,
        next_sleep
    );
    Ok(next_sleep)
}

#[allow(clippy::cast_precision_loss)]
fn compute_alias_refresh_sleep(
    peer_count: usize,
    miss_count: usize,
    alias_refresh_freq: u64,
) -> Result<u64, Error> {
    let normal_sleep = alias_refresh_freq
        .checked_mul(60 * 60)
        .ok_or_else(|| anyhow!("summars-refresh-alias overflow: {alias_refresh_freq} hours"))?;
    let sleep = if peer_count == 0 {
        normal_sleep
    } else {
        let miss_perc = (miss_count as f64 / peer_count as f64) * 100.0;
        if miss_perc <= 5.0 {
            normal_sleep
        } else if miss_perc <= 10.0 {
            60 * 60
        } else if miss_perc <= 25.0 {
            10 * 60
        } else {
            60
        }
    };
    Ok(sleep)
}

pub async fn summars_refreshalias(
    p: Plugin<PluginState>,
    _v: serde_json::Value,
) -> Result<serde_json::Value, Error> {
    match refresh_alias(p.clone()).await {
        Ok(_s) => Ok(json!({"result":"success"})),
        Err(e) => Err(anyhow!("Error in refresh_alias thread: {e}")),
    }
}

#[allow(clippy::cast_precision_loss)]
#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::cast_sign_loss)]
pub async fn trace_availability(plugin: Plugin<PluginState>) -> Result<(), Error> {
    let rpc_path = make_rpc_path(&plugin);
    let mut rpc = ClnRpc::new(&rpc_path).await?;

    let summarsdir = Path::new(&plugin.configuration().lightning_dir).join("summars");
    let availdbfile = summarsdir.join("availdb.json");
    let availdbtmp = summarsdir.join("availdb.json.tmp");
    let availdbfilecontent = fs::read_to_string(&availdbfile).await;
    let mut persistpeers: BTreeMap<PublicKey, PeerAvailability>;

    match availdbfilecontent {
        Ok(file) => {
            if file.trim().is_empty() {
                persistpeers = BTreeMap::new();
            } else {
                persistpeers = match serde_json::from_str(&file) {
                    Ok(peers) => peers,
                    Err(e) => {
                        log::warn!(
                            "Could not parse {}: {}. Starting with empty availability DB.",
                            availdbfile.display(),
                            e
                        );
                        BTreeMap::new()
                    }
                };
            }
        }
        Err(e) => {
            log::warn!(
                "Could not open {}: {}. Maybe this is the first time using summars? \
            Creating new file.",
                availdbfile.display(),
                e
            );
            fs::create_dir_all(&summarsdir).await?;
            fs::write(&availdbfile, "{}").await?;
            persistpeers = BTreeMap::new();
        }
    }

    {
        *plugin.state().avail.lock() = persistpeers.clone();
    }

    loop {
        let sleep_interval = plugin.state().config.lock().availability_interval;
        time::sleep(Duration::from_secs(sleep_interval)).await;
        {
            let (summary_availability_window, summary_availability_interval) = {
                let config = plugin.state().config.lock();
                (
                    config.availability_window as f64,
                    config.availability_interval as f64,
                )
            };
            let avail_window = 60.0 * 60.0 * summary_availability_window;

            let mut channels = rpc
                .call_typed(&ListpeerchannelsRequest {
                    id: None,
                    short_channel_id: None,
                    channel_id: None,
                })
                .await?
                .channels;
            channels.retain(is_active_state);

            let mut active_peers: BTreeMap<PublicKey, bool> = BTreeMap::new();
            for chan in channels {
                active_peers
                    .entry(chan.peer_id)
                    .and_modify(|connected| *connected |= chan.peer_connected)
                    .or_insert(chan.peer_connected);
            }

            for (peer_id, peer_connected) in active_peers {
                update_peer_availability(
                    &mut persistpeers,
                    peer_id,
                    peer_connected,
                    avail_window,
                    summary_availability_interval,
                );
            }
            *plugin.state().avail.lock() = persistpeers.clone();
            fs::write(&availdbtmp, serde_json::to_string(&persistpeers)?).await?;
            fs::rename(&availdbtmp, &availdbfile).await?;
        }
    }
}

#[allow(clippy::cast_precision_loss)]
fn update_peer_availability(
    persistpeers: &mut BTreeMap<PublicKey, PeerAvailability>,
    peer_id: PublicKey,
    peer_connected: bool,
    avail_window: f64,
    interval: f64,
) {
    let editpeer = persistpeers.entry(peer_id).or_insert(PeerAvailability {
        count: 0,
        connected: peer_connected,
        avail: if peer_connected { 1.0 } else { 0.0 },
    });
    let new_count = editpeer.count + 1;
    let leadwin = f64::max(
        f64::min(avail_window, new_count as f64 * interval),
        interval,
    );
    let samples = leadwin / interval;
    let alpha = 1.0 / samples;
    let beta = 1.0 - alpha;

    editpeer.connected = peer_connected;
    let sample = if peer_connected { 1.0 } else { 0.0 };
    editpeer.avail = sample * alpha + editpeer.avail * beta;
    editpeer.count = new_count;
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    #[test]
    fn test_update_peer_availability_initial_samples() {
        let mut peers = BTreeMap::new();
        let peer = PublicKey::from_str(
            "020000000000000000000000000000000000000000000000000000000000000001",
        )
        .unwrap();
        let window = 72.0 * 3600.0;
        let interval = 300.0;

        // Tick 1: connected -> 1.0
        update_peer_availability(&mut peers, peer, true, window, interval);
        assert_eq!(peers[&peer].count, 1);
        assert!((peers[&peer].avail - 1.0).abs() < 1e-12);

        // Tick 2: disconnected -> average of [1, 0] = 0.5 (sample #1 must not be overwritten)
        update_peer_availability(&mut peers, peer, false, window, interval);
        assert_eq!(peers[&peer].count, 2);
        assert!((peers[&peer].avail - 0.5).abs() < 1e-12);

        // Tick 3: connected -> average of [1, 0, 1] = 2/3
        update_peer_availability(&mut peers, peer, true, window, interval);
        assert_eq!(peers[&peer].count, 3);
        assert!((peers[&peer].avail - (2.0 / 3.0)).abs() < 1e-12);
    }

    #[test]
    fn test_compute_alias_refresh_sleep_checked() {
        assert_eq!(compute_alias_refresh_sleep(0, 0, 24).unwrap(), 24 * 3600);
        assert!(compute_alias_refresh_sleep(0, 0, i64::MAX as u64).is_err());
        assert!(compute_alias_refresh_sleep(100, 5, i64::MAX as u64).is_err());
        assert_eq!(compute_alias_refresh_sleep(100, 10, 24).unwrap(), 3600);
        assert_eq!(compute_alias_refresh_sleep(100, 25, 24).unwrap(), 600);
        assert_eq!(compute_alias_refresh_sleep(100, 50, 24).unwrap(), 60);
    }
}
