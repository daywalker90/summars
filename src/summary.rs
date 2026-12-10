use std::{cmp::Reverse, collections::HashMap, fmt::Write, sync::Arc, time::Duration};

use anyhow::{Error, anyhow};
use cln_plugin::Plugin;
use cln_rpc::{
    ClnRpc,
    model::{
        requests::{
            GetinfoRequest,
            ListclosedchannelsRequest,
            ListfundsRequest,
            ListpeerchannelsRequest,
            ListpeersRequest,
            PingRequest,
        },
        responses::{
            GetinfoAddressType,
            GetinfoBindingType,
            GetinfoResponse,
            ListfundsOutputs,
            ListfundsOutputsStatus,
            ListfundsResponse,
            ListpeerchannelsChannels,
            ListpeersPeers,
        },
    },
    primitives::{Amount, ChannelState, PublicKey},
};
use serde_json::{Map, Value, json};
use tabled::{
    Table,
    builder::Builder,
    grid::records::vec_records::Text,
    settings::{
        Alignment,
        Modify,
        Panel,
        object::{Columns, Rows},
    },
};
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout},
};

use crate::{
    config::validateargs,
    forwards::{format_forwards, gather_forwards_data},
    invoices::{format_invoices, gather_invoices_data},
    pays::{format_pays, gather_pays_data},
    structs::{
        ChannelVisibility,
        ClosedChannels,
        ClosedChannelsColumns,
        Config,
        ConnectionStatus,
        Forwards,
        FullNodeData,
        GraphCharset,
        Invoices,
        MISSING_VALUE,
        NodeSummary,
        Pays,
        PluginState,
        ShortChannelState,
        Summary,
        SummaryColumns,
        TableColumn,
    },
    util::{
        LocaleFormatters,
        apply_cell_width_fast,
        apply_column_width,
        draw_chans_graph,
        format_host_port,
        get_alias,
        is_active_state,
        make_channel_flags,
        make_rpc_path,
        malformed_entries_footer,
        perc_trunc_u64,
        rounded_div_u64,
    },
};

const PING_TIMEOUT_MS: u64 = 5000;

pub async fn summary(
    plugin: Plugin<PluginState>,
    args: serde_json::Value,
) -> Result<serde_json::Value, Error> {
    let now = Instant::now();

    let rpc_path = make_rpc_path(&plugin);
    let mut rpc = ClnRpc::new(&rpc_path).await?;

    let mut config = plugin.state().config.lock().clone();
    validateargs(args, &mut config)?;
    log::debug!("Args validated. Total: {}ms", now.elapsed().as_millis());

    let getinfo = rpc.call_typed(&GetinfoRequest {}).await?;
    log::debug!("Getinfo. Total: {}ms", now.elapsed().as_millis());

    let peers = rpc
        .call_typed(&ListpeersRequest {
            id: None,
            level: None,
        })
        .await?
        .peers;
    log::debug!("Listpeers. Total: {}ms", now.elapsed().as_millis());
    let peer_channels = rpc
        .call_typed(&ListpeerchannelsRequest {
            id: None,
            short_channel_id: None,
            channel_id: None,
        })
        .await?
        .channels;
    log::debug!("Listpeerchannels. Total: {}ms", now.elapsed().as_millis());

    let funds = rpc
        .call_typed(&ListfundsRequest { spent: Some(false) })
        .await?;
    log::debug!("Listfunds. Total: {}ms", now.elapsed().as_millis());

    let mut graph_max_chan_side_msat = 0_u64;
    for channel in peer_channels
        .iter()
        .filter(|channel| !is_chan_filtered(&config, channel))
    {
        if let Some(to_us) = channel.to_us_msat.map(|a| Amount::msat(&a)) {
            if let Some(total) = channel.total_msat.map(|a| Amount::msat(&a)) {
                let Some(to_them) = total.checked_sub(to_us) else {
                    continue;
                };
                graph_max_chan_side_msat = graph_max_chan_side_msat.max(to_us).max(to_them);
            } else {
                graph_max_chan_side_msat = graph_max_chan_side_msat.max(to_us);
            }
        }
    }

    let mut full_node_data = FullNodeData::new(getinfo.id, graph_max_chan_side_msat);

    build_node_data(
        now,
        &peer_channels,
        &peers,
        &config,
        &mut rpc,
        plugin.clone(),
        &mut full_node_data,
    )
    .await?;

    node_data_to_output(now, &config, &mut full_node_data, &getinfo, &funds)
}

async fn build_node_data(
    now: Instant,
    peer_channels: &[ListpeerchannelsChannels],
    peers: &[ListpeersPeers],
    config: &Config,
    rpc: &mut ClnRpc,
    plugin: Plugin<PluginState>,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    let mut channel_map = build_channels_map(
        now,
        peer_channels,
        peers,
        config,
        &plugin,
        full_node_data,
        rpc,
    )
    .await?;

    let plugin_pings = plugin.clone();
    tokio::try_join!(
        get_pings(plugin_pings, config, &mut channel_map),
        gather_secondary_tables(now, peer_channels, config, rpc, plugin, full_node_data),
    )?;
    log::debug!("Got pings. Total: {}ms", now.elapsed().as_millis());

    let mut channel_vec = channel_map.into_values().collect::<Vec<Summary>>();
    sort_summary(config, &mut channel_vec);
    full_node_data.channels = channel_vec;
    log::debug!(
        "End of channels table. Total: {}ms",
        now.elapsed().as_millis()
    );

    Ok(())
}

async fn gather_secondary_tables(
    now: Instant,
    peer_channels: &[ListpeerchannelsChannels],
    config: &Config,
    rpc: &mut ClnRpc,
    plugin: Plugin<PluginState>,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    if config.closed_channels > 0 {
        gather_closed_channels_data(rpc, plugin.clone(), config, now, full_node_data).await?;
        log::debug!(
            "End of closed channels table. Total: {}ms",
            now.elapsed().as_millis()
        );
    }

    if config.forwards > 0 {
        gather_forwards_data(
            rpc,
            peer_channels,
            plugin.clone(),
            config,
            now,
            full_node_data,
        )
        .await?;
        log::debug!(
            "End of forwards table. Total: {}ms",
            now.elapsed().as_millis()
        );
    }

    if config.pays > 0 {
        gather_pays_data(rpc, plugin.clone(), config, now, full_node_data).await?;
        log::debug!("End of pays table. Total: {}ms", now.elapsed().as_millis());
    }

    if config.invoices > 0 {
        gather_invoices_data(plugin.clone(), rpc, config, now, full_node_data).await?;
        log::debug!(
            "End of invoices table. Total: {}ms",
            now.elapsed().as_millis()
        );
    }

    Ok(())
}

fn forwards_to_json_value(forwards: Vec<Forwards>) -> Value {
    let mut arr = Vec::with_capacity(forwards.len());
    for fw in forwards {
        let mut map = Map::new();
        map.insert("received_time".to_owned(), Value::from(fw.received_time));
        map.insert("resolved_time".to_owned(), Value::from(fw.resolved_time));
        map.insert("in_alias".to_owned(), Value::String(fw.in_alias));
        map.insert("out_alias".to_owned(), Value::String(fw.out_alias));
        map.insert(
            "in_channel".to_owned(),
            Value::String(fw.in_channel.to_string()),
        );
        map.insert(
            "out_channel".to_owned(),
            Value::String(fw.out_channel.to_string()),
        );
        map.insert("in_msats".to_owned(), Value::from(fw.in_msats));
        map.insert("out_msats".to_owned(), Value::from(fw.out_msats));
        map.insert("fee_msats".to_owned(), Value::from(fw.fee_msats));
        map.insert("eff_fee_ppm".to_owned(), Value::from(fw.eff_fee_ppm));
        arr.push(Value::Object(map));
    }
    Value::Array(arr)
}

fn pays_to_json_value(pays: Vec<Pays>) -> Value {
    let mut arr = Vec::with_capacity(pays.len());
    for pay in pays {
        let mut map = Map::new();
        map.insert("completed_at".to_owned(), Value::from(pay.completed_at));
        map.insert("payment_hash".to_owned(), Value::String(pay.payment_hash));
        if let Some(v) = pay.msats_requested {
            map.insert("msats_requested".to_owned(), Value::from(v));
        }
        map.insert("msats_sent".to_owned(), Value::from(pay.msats_sent));
        if let Some(v) = pay.fee_msats {
            map.insert("fee_msats".to_owned(), Value::from(v));
        }
        if let Some(v) = pay.destination {
            map.insert("destination".to_owned(), Value::String(v));
        }
        if let Some(v) = pay.description {
            map.insert("description".to_owned(), Value::String(v));
        }
        map.insert("preimage".to_owned(), Value::String(pay.preimage));
        arr.push(Value::Object(map));
    }
    Value::Array(arr)
}

fn invoices_to_json_value(invoices: Vec<Invoices>) -> Value {
    let mut arr = Vec::with_capacity(invoices.len());
    for inv in invoices {
        let mut map = Map::new();
        map.insert("paid_at".to_owned(), Value::from(inv.paid_at));
        map.insert("label".to_owned(), Value::String(inv.label));
        map.insert(
            "description".to_owned(),
            inv.description.map_or(Value::Null, Value::String),
        );
        map.insert("msats_received".to_owned(), Value::from(inv.msats_received));
        map.insert("payment_hash".to_owned(), Value::String(inv.payment_hash));
        map.insert("preimage".to_owned(), Value::String(inv.preimage));
        arr.push(Value::Object(map));
    }
    Value::Array(arr)
}

fn sum_confirmed_utxos(outputs: &[ListfundsOutputs]) -> Result<(usize, u64), Error> {
    let mut num_utxos: usize = 0;
    let mut utxo_amt: u64 = 0;
    for utxo in outputs {
        if let ListfundsOutputsStatus::CONFIRMED = utxo.status {
            num_utxos = num_utxos
                .checked_add(1)
                .ok_or_else(|| anyhow!("Confirmed UTXO count overflow"))?;
            utxo_amt = utxo_amt
                .checked_add(Amount::msat(&utxo.amount_msat))
                .ok_or_else(|| anyhow!("Confirmed UTXO amount sum overflow"))?;
        }
    }
    Ok((num_utxos, utxo_amt))
}

fn accumulate_available_msat(
    slot: &mut u64,
    balance_msat: u64,
    reserve_msat: u64,
    label: &str,
) -> Result<(), Error> {
    if let Some(avail) = balance_msat.checked_sub(reserve_msat) {
        *slot = slot
            .checked_add(avail)
            .ok_or_else(|| anyhow!("{label} capacity sum overflow: {slot} + {avail}"))?;
    }
    Ok(())
}

fn node_data_to_output(
    now: Instant,
    config: &Config,
    node_data: &mut FullNodeData,
    getinfo: &GetinfoResponse,
    funds: &ListfundsResponse,
) -> Result<serde_json::Value, Error> {
    let addr_str = get_addrstr(getinfo);

    let (num_utxos, utxo_amt) = sum_confirmed_utxos(&funds.outputs)?;

    let mut fmts = LocaleFormatters::new(&config.locale)?;
    let utxo_amount = format!("{} BTC", fmts.u64_to_btc_string(utxo_amt));
    let avail_out = format!(
        "{} BTC",
        fmts.u64_to_btc_string(node_data.node_summary.avail_out)
    );
    let avail_in = format!(
        "{} BTC",
        fmts.u64_to_btc_string(node_data.node_summary.avail_in)
    );
    let fees_collected = format!(
        "{} BTC",
        fmts.u64_to_btc_string(Amount::msat(&getinfo.fees_collected_msat))
    );

    if config.json {
        let channels = serde_json::to_value(std::mem::take(&mut node_data.channels))?;
        let closed_channels = serde_json::to_value(std::mem::take(&mut node_data.closed_channels))?;
        let forwards = forwards_to_json_value(std::mem::take(&mut node_data.forwards));
        let pays = pays_to_json_value(std::mem::take(&mut node_data.pays));
        let invoices = invoices_to_json_value(std::mem::take(&mut node_data.invoices));
        let totals = serde_json::to_value(node_data.totals)?;
        let out = json!({
            "info": {
                "address": addr_str,
                "num_utxos": num_utxos,
                "utxo_amount": utxo_amount,
                "num_channels": node_data.node_summary.channel_count,
                "num_connected": node_data.node_summary.num_connected,
                "num_gossipers": node_data.node_summary.num_gossipers,
                "avail_out": avail_out,
                "avail_in": avail_in,
                "fees_collected": fees_collected,
            },
            "channels": channels,
            "closed_channels": closed_channels,
            "forwards": forwards,
            "pays": pays,
            "invoices": invoices,
            "totals": totals,
        });
        log::debug!("Build json output. Total: {}ms", now.elapsed().as_millis());
        Ok(out)
    } else {
        let mut sumtable = build_summary_table(config, node_data, &fmts)?;
        log::debug!("Format summary. Total: {}ms", now.elapsed().as_millis());

        if node_data.node_summary.filter_count > 0 {
            sumtable.with(Panel::footer(format!(
                "\n {} channel{} filtered.",
                node_data.node_summary.filter_count,
                if node_data.node_summary.filter_count == 1 {
                    ""
                } else {
                    "s"
                }
            )));
            sumtable.with(Modify::new(Rows::last()).with(Alignment::left()));
        }

        if node_data.malformed_counts.channels > 0 {
            sumtable.with(Panel::footer(malformed_entries_footer(
                node_data.malformed_counts.channels,
            )));
            sumtable.with(Modify::new(Rows::last()).with(Alignment::left()));
        }

        let mut result = format!(
            "address={}\n\
             num_utxos={}\n\
             utxo_amount={}\n\
             num_channels={}\n\
             num_connected={}\n\
             num_gossipers={}\n\
             avail_out={}\n\
             avail_in={}\n\
             fees_collected={}\n\
             channels_flags=P:private O:offline S:spliceable\n",
            addr_str,
            num_utxos,
            utxo_amount,
            node_data.node_summary.channel_count,
            node_data.node_summary.num_connected,
            node_data.node_summary.num_gossipers,
            avail_out,
            avail_in,
            fees_collected,
        );
        writeln!(result, "{sumtable}")?;
        drop(sumtable);

        if config.closed_channels > 0 {
            format_closed_channels(config, node_data, &mut fmts, &mut result)?;
            log::debug!(
                "Format closed channels. Total: {}ms",
                now.elapsed().as_millis()
            );
        }
        if config.forwards > 0 {
            format_forwards(config, node_data, &mut fmts, &mut result)?;
            log::debug!("Format forwards. Total: {}ms", now.elapsed().as_millis());
        }
        if config.pays > 0 {
            format_pays(config, node_data, &mut fmts, &mut result)?;
            log::debug!("Format pays. Total: {}ms", now.elapsed().as_millis());
        }
        if config.invoices > 0 {
            format_invoices(config, node_data, &mut fmts, &mut result)?;
            log::debug!("Format invoices. Total: {}ms", now.elapsed().as_millis());
        }

        let mut out = Map::with_capacity(2);
        out.insert("format-hint".to_owned(), Value::String("simple".to_owned()));
        out.insert("result".to_owned(), Value::String(result));
        Ok(Value::Object(out))
    }
}

async fn build_channels_map(
    now: Instant,
    peer_channels: &[ListpeerchannelsChannels],
    peers: &[ListpeersPeers],
    config: &Config,
    plugin: &Plugin<PluginState>,
    full_node_data: &mut FullNodeData,
    rpc: &mut ClnRpc,
) -> Result<HashMap<usize, Summary>, Error> {
    full_node_data.node_summary = NodeSummary {
        num_gossipers: peers.iter().filter(|s| s.num_channels == 0).count(),
        ..Default::default()
    };

    let mut channel_map = HashMap::with_capacity(peer_channels.len());
    for (id, chan) in peer_channels.iter().enumerate() {
        if is_chan_filtered(config, chan) {
            full_node_data.node_summary.filter_count += 1;
            continue;
        }
        let to_us_msat = chan.to_us_msat.map(|a| Amount::msat(&a));
        let total_msat = chan.total_msat.map(|a| Amount::msat(&a));
        let to_them_msat = match (total_msat, to_us_msat) {
            (Some(total), Some(to_us)) => match total.checked_sub(to_us) {
                Some(to_them) => Some(to_them),
                None => {
                    log::warn!(
                        "Skipping malformed channel with {}: to_us_msat ({to_us}) greater than total_msat ({total})",
                        chan.peer_id
                    );
                    full_node_data.malformed_counts.channels += 1;
                    continue;
                }
            },
            _ => None,
        };

        let alias = get_alias(rpc, plugin, chan.peer_id).await?;

        let avail = plugin
            .state()
            .avail
            .lock()
            .get(&chan.peer_id)
            .map(|a| a.avail);

        let splicing = match plugin.state().node_features.lock().get(&chan.peer_id) {
            Some(f) => f.contains(&62u16) || f.contains(&63u16),
            None => false,
        };

        let summary = match chan_to_summary(
            config,
            chan,
            alias,
            avail,
            full_node_data.graph_max_chan_side_msat,
            splicing,
        ) {
            Ok(summary) => summary,
            Err(e) => {
                log::warn!("Skipping malformed channel with {}: {e}", chan.peer_id);
                full_node_data.malformed_counts.channels += 1;
                continue;
            }
        };

        if matches!(
            chan.state,
            ChannelState::CHANNELD_NORMAL | ChannelState::CHANNELD_AWAITING_SPLICE
        ) {
            if let (Some(to_us), Some(our_reserve)) =
                (to_us_msat, chan.our_reserve_msat.map(|a| Amount::msat(&a)))
            {
                accumulate_available_msat(
                    &mut full_node_data.node_summary.avail_out,
                    to_us,
                    our_reserve,
                    "Available outbound",
                )?;
            }
            if let (Some(to_them), Some(their_reserve)) = (
                to_them_msat,
                chan.their_reserve_msat.map(|a| Amount::msat(&a)),
            ) {
                accumulate_available_msat(
                    &mut full_node_data.node_summary.avail_in,
                    to_them,
                    their_reserve,
                    "Available inbound",
                )?;
            }
        }

        channel_map.insert(id, summary);

        if is_active_state(chan) {
            if chan.peer_connected {
                full_node_data.node_summary.num_connected += 1;
            }
            full_node_data.node_summary.channel_count += 1;
        }
    }
    log::debug!("First summary-loop. Total: {}ms", now.elapsed().as_millis());
    Ok(channel_map)
}

fn is_chan_filtered(config: &Config, chan: &ListpeerchannelsChannels) -> bool {
    let is_excluded_state = config
        .exclude_channel_states
        .channel_states
        .contains(&ShortChannelState(chan.state));

    let is_chan_vis_filtered =
        if let Some(excl_vis) = &config.exclude_channel_states.channel_visibility {
            match excl_vis {
                ChannelVisibility::Private => chan.private == Some(true),
                ChannelVisibility::Public => chan.private == Some(false),
            }
        } else {
            false
        };

    let is_chan_con_status_filtered =
        if let Some(excl_conn) = &config.exclude_channel_states.connection_status {
            match excl_conn {
                ConnectionStatus::Online => chan.peer_connected,
                ConnectionStatus::Offline => !chan.peer_connected,
            }
        } else {
            false
        };

    is_excluded_state || is_chan_vis_filtered || is_chan_con_status_filtered
}

fn chan_to_summary(
    config: &Config,
    chan: &ListpeerchannelsChannels,
    alias: String,
    avail: Option<f64>,
    graph_max_chan_side_msat: u64,
    splicing: bool,
) -> Result<Summary, Error> {
    let statestr = ShortChannelState(chan.state);

    let to_us_msat = chan.to_us_msat.map(|a| Amount::msat(&a));
    let total_msat = chan.total_msat.map(|a| Amount::msat(&a));
    let to_them_msat = match (total_msat, to_us_msat) {
        (Some(total), Some(to_us)) => Some(total.checked_sub(to_us).ok_or_else(|| {
            anyhow!(
                "Channel with {} has to_us_msat ({to_us}) greater than total_msat ({total})",
                chan.peer_id
            )
        })?),
        _ => None,
    };

    let (in_base, in_ppm) = chan
        .updates
        .as_ref()
        .and_then(|upd| upd.remote.as_ref())
        .map_or((None, None), |rem| {
            (
                Some(rem.fee_base_msat.msat()),
                Some(rem.fee_proportional_millionths),
            )
        });

    let graph_sats = if config.columns.contains(&SummaryColumns::GRAPH_SATS) {
        match (to_us_msat, to_them_msat) {
            (Some(to_us), Some(to_them)) => {
                draw_chans_graph(config, to_us, to_them, graph_max_chan_side_msat)
            }
            _ => MISSING_VALUE.to_owned(),
        }
    } else {
        String::new()
    };

    let private = chan.private.unwrap_or(false);

    Ok(Summary {
        graph_sats,
        out_sats: to_us_msat.map(|v| rounded_div_u64(v, 1_000)),
        in_sats: to_them_msat.map(|v| rounded_div_u64(v, 1_000)),
        total_sats: total_msat.map(|v| rounded_div_u64(v, 1_000)),
        scid_raw: chan.short_channel_id,
        scid: chan
            .short_channel_id
            .map_or_else(|| "PENDING".to_owned(), |s| s.to_string()),
        min_htlc: chan
            .minimum_htlc_out_msat
            .map(|a| rounded_div_u64(a.msat(), 1_000)),
        max_htlc: chan
            .maximum_htlc_out_msat
            .map(|a| rounded_div_u64(a.msat(), 1_000)),
        flag: make_channel_flags(private, !chan.peer_connected, splicing),
        private,
        offline: !chan.peer_connected,
        splicing,
        base: chan.fee_base_msat.map(|a| Amount::msat(&a)),
        in_base,
        ppm: chan.fee_proportional_millionths,
        in_ppm,
        alias: if config.utf8 {
            alias
        } else {
            alias.replace(|c: char| !c.is_ascii(), "?")
        },
        peer_id: chan.peer_id,
        uptime: avail.map(|a| a * 100.0),
        htlcs: chan.htlcs.as_ref().map_or(0, Vec::len),
        state: statestr.to_string(),
        perc_us: match (to_us_msat, total_msat) {
            (Some(to_us), Some(total)) => perc_trunc_u64(to_us, total),
            _ => None,
        },
        ping: None,
    })
}

async fn get_pings(
    plugin: Plugin<PluginState>,
    config: &Config,
    table: &mut HashMap<usize, Summary>,
) -> Result<(), Error> {
    let rpc_path = make_rpc_path(&plugin);

    if config.columns.contains(&SummaryColumns::PING) || config.sort_by == SummaryColumns::PING {
        let mut peer_table: HashMap<PublicKey, Vec<usize>> = HashMap::with_capacity(table.len());
        for (id, chan) in table.iter() {
            if !chan.offline {
                peer_table.entry(chan.peer_id).or_default().push(*id);
            }
        }
        let concurrency_limit = std::cmp::max(peer_table.len() / 10, 5);
        let semaphore = Arc::new(Semaphore::new(concurrency_limit));
        let mut handles = Vec::new();
        for (peer_id, internal_ids) in peer_table {
            let permit = semaphore.clone().acquire_owned().await?;
            let rpc_path_clone = rpc_path.clone();
            handles.push(tokio::spawn(async move {
                let Ok(mut rpc) = ClnRpc::new(rpc_path_clone).await else {
                    log::warn!("Could not connect to CLN, skipping ping");
                    drop(permit);
                    return (internal_ids, None);
                };
                log::trace!(
                    "Pinging {}: {}",
                    internal_ids
                        .iter()
                        .map(std::string::ToString::to_string)
                        .collect::<Vec<String>>()
                        .join("/"),
                    peer_id
                );
                let now = Instant::now();
                let ping = timeout(
                    Duration::from_millis(PING_TIMEOUT_MS),
                    rpc.call_typed(&PingRequest {
                        len: None,
                        pongbytes: None,
                        id: peer_id,
                    }),
                )
                .await;
                let elapsed = if let Ok(a_p) = ping {
                    if let Ok(_p) = a_p {
                        let elap = u64::try_from(now.elapsed().as_millis()).unwrap();
                        log::trace!("Pinged {peer_id} in {elap}ms");
                        Some(elap)
                    } else {
                        log::trace!("Pinging {peer_id} failed");
                        None
                    }
                } else {
                    log::trace!("Pinging {peer_id} timed out");
                    None
                };

                drop(permit);
                (internal_ids, elapsed)
            }));
        }
        for h in handles {
            let result = h.await?;
            for id in result.0 {
                table.get_mut(&id).unwrap().ping = result.1;
            }
        }
    }
    Ok(())
}

fn sort_summary(config: &Config, table: &mut [Summary]) {
    macro_rules! sort_by_key {
        ($key:expr_2021) => {
            if config.sort_reverse {
                table.sort_by_key(|x| Reverse($key(x)));
            } else {
                table.sort_by_key($key);
            }
        };
    }

    macro_rules! sort_by_opt_key {
        ($key:expr_2021) => {
            table.sort_by(|a, b| match ($key(a), $key(b)) {
                (Some(va), Some(vb)) => {
                    let ord = va.cmp(&vb);
                    if config.sort_reverse {
                        ord.reverse()
                    } else {
                        ord
                    }
                }
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
        };
    }

    match config.sort_by {
        SummaryColumns::OUT_SATS => sort_by_opt_key!(|x: &Summary| x.out_sats),
        SummaryColumns::IN_SATS => sort_by_opt_key!(|x: &Summary| x.in_sats),
        SummaryColumns::TOTAL_SATS => sort_by_opt_key!(|x: &Summary| x.total_sats),
        SummaryColumns::MIN_HTLC => sort_by_opt_key!(|x: &Summary| x.min_htlc),
        SummaryColumns::MAX_HTLC => sort_by_opt_key!(|x: &Summary| x.max_htlc),
        SummaryColumns::FLAG => sort_by_key!(|x: &Summary| x.flag.clone()),
        SummaryColumns::BASE => sort_by_opt_key!(|x: &Summary| x.base),
        SummaryColumns::PPM => sort_by_opt_key!(|x: &Summary| x.ppm),
        SummaryColumns::PEER_ID => sort_by_key!(|x: &Summary| x.peer_id),
        SummaryColumns::HTLCS => sort_by_key!(|x: &Summary| x.htlcs),
        SummaryColumns::STATE => sort_by_key!(|x: &Summary| x.state.clone()),
        SummaryColumns::PING => sort_by_opt_key!(|x: &Summary| x.ping),
        SummaryColumns::SCID | SummaryColumns::GRAPH_SATS => {
            sort_by_opt_key!(|x: &Summary| x.scid_raw);
        }
        SummaryColumns::IN_BASE => sort_by_opt_key!(|x: &Summary| x.in_base),
        SummaryColumns::IN_PPM => sort_by_opt_key!(|x: &Summary| x.in_ppm),
        SummaryColumns::ALIAS => sort_by_key!(|x: &Summary| {
            x.alias
                .chars()
                .filter(|c| c.is_ascii() && !c.is_whitespace() && *c != '@')
                .collect::<String>()
                .to_ascii_lowercase()
        }),
        SummaryColumns::UPTIME => table.sort_by(|a, b| match (a.uptime, b.uptime) {
            (Some(va), Some(vb)) => {
                let ord = va.partial_cmp(&vb).unwrap_or(std::cmp::Ordering::Equal);
                if config.sort_reverse {
                    ord.reverse()
                } else {
                    ord
                }
            }
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }),
        SummaryColumns::PERC_US => table.sort_by(|a, b| match (a.perc_us, b.perc_us) {
            (Some(va), Some(vb)) => {
                let ord = va.partial_cmp(&vb).unwrap_or(std::cmp::Ordering::Equal);
                if config.sort_reverse {
                    ord.reverse()
                } else {
                    ord
                }
            }
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }),
    }
}

#[allow(clippy::too_many_lines)]
fn build_summary_table(
    config: &Config,
    node_data: &mut FullNodeData,
    fmts: &LocaleFormatters,
) -> Result<Table, Error> {
    let channels = std::mem::take(&mut node_data.channels);
    let cols = &config.columns;

    let mut rows = Vec::with_capacity(channels.len() + 1);
    let headers: Vec<Text<String>> = cols
        .iter()
        .map(|col| {
            let text = if *col == SummaryColumns::GRAPH_SATS {
                let draw_utf8 = GraphCharset::new_utf8();
                let draw_ascii = GraphCharset::new_ascii();
                let draw = if config.utf8 { &draw_utf8 } else { &draw_ascii };
                let btc_str = fmts.u64_to_btc_string(node_data.graph_max_chan_side_msat);
                format!(
                    "{}{:<12} OUT GRAPH_SATS IN {:>14}{}",
                    draw.left, btc_str, btc_str, draw.right
                )
            } else {
                col.to_string()
            };
            Text::new(text)
        })
        .collect();
    rows.push(headers);

    let mut needs_alias_width = false;

    for mut ch in channels {
        let mut row = Vec::with_capacity(cols.len());
        for col in cols {
            let cell = match col {
                SummaryColumns::GRAPH_SATS => std::mem::take(&mut ch.graph_sats),
                SummaryColumns::OUT_SATS => ch
                    .out_sats
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
                SummaryColumns::IN_SATS => ch
                    .in_sats
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
                SummaryColumns::TOTAL_SATS => ch
                    .total_sats
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
                SummaryColumns::SCID => std::mem::take(&mut ch.scid),
                SummaryColumns::MAX_HTLC => ch
                    .max_htlc
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
                SummaryColumns::MIN_HTLC => ch
                    .min_htlc
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
                SummaryColumns::FLAG => std::mem::take(&mut ch.flag),
                SummaryColumns::BASE => ch
                    .base
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
                SummaryColumns::IN_BASE => ch
                    .in_base
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
                SummaryColumns::PPM => ch.ppm.map_or_else(
                    || MISSING_VALUE.to_owned(),
                    |v| fmts.u64_to_sat_string(u64::from(v)),
                ),
                SummaryColumns::IN_PPM => ch.in_ppm.map_or_else(
                    || MISSING_VALUE.to_owned(),
                    |v| fmts.u64_to_sat_string(u64::from(v)),
                ),
                SummaryColumns::ALIAS => apply_cell_width_fast(
                    std::mem::take(&mut ch.alias),
                    config.max_alias_length,
                    &mut needs_alias_width,
                ),
                SummaryColumns::PEER_ID => ch.peer_id.to_string(),
                SummaryColumns::UPTIME => ch.uptime.map_or_else(
                    || MISSING_VALUE.to_owned(),
                    |av| {
                        if av < 0.0 {
                            MISSING_VALUE.to_owned()
                        } else {
                            format!("{}%", av.round())
                        }
                    },
                ),
                SummaryColumns::HTLCS => ch.htlcs.to_string(),
                SummaryColumns::STATE => std::mem::take(&mut ch.state),
                SummaryColumns::PERC_US => ch.perc_us.map_or_else(
                    || MISSING_VALUE.to_owned(),
                    |p| {
                        if p < 0.0 {
                            MISSING_VALUE.to_owned()
                        } else {
                            format!("{p:.1}%")
                        }
                    },
                ),
                SummaryColumns::PING => ch
                    .ping
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
            };
            row.push(Text::new(cell));
        }
        rows.push(row);
    }

    let mut sumtable = Builder::from_vec(rows).build();
    config.style.apply(&mut sumtable);

    for (idx, col) in cols.iter().enumerate() {
        if SummaryColumns::NUMERICAL.contains(col)
            || SummaryColumns::OPTIONAL_NUMERICAL.contains(col)
            || matches!(
                col,
                SummaryColumns::HTLCS | SummaryColumns::UPTIME | SummaryColumns::PERC_US
            )
        {
            sumtable.with(Modify::new(Columns::one(idx)).with(Alignment::right()));
        } else if matches!(col, SummaryColumns::FLAG | SummaryColumns::STATE) {
            sumtable.with(Modify::new(Columns::one(idx)).with(Alignment::center()));
        }
        if *col == SummaryColumns::ALIAS {
            apply_column_width(
                &mut sumtable,
                idx,
                config.max_alias_length,
                needs_alias_width,
            )?;
        }
    }

    sumtable.with(Modify::new(Rows::first()).with(Alignment::center()));
    Ok(sumtable)
}

fn get_addrstr(getinfo: &GetinfoResponse) -> String {
    let address = getinfo
        .address
        .iter()
        .find(|x| matches!(x.item_type, GetinfoAddressType::IPV4) && x.address.is_some())
        .or_else(|| getinfo.address.iter().find(|x| x.address.is_some()))
        .or_else(|| getinfo.address.first());

    if let Some(a) = address {
        return format!(
            "{}@{}",
            getinfo.id,
            format_host_port(a.address.as_deref().unwrap_or("missing address"), a.port)
        );
    }

    if let Some(bind) = &getinfo.binding {
        let bindaddr = bind
            .iter()
            .find(|x| matches!(x.item_type, GetinfoBindingType::IPV4) && x.address.is_some())
            .or_else(|| bind.iter().find(|x| x.address.is_some()));
        if let Some(baddr) = bindaddr {
            return format!(
                "{}@{}",
                getinfo.id,
                format_host_port(
                    baddr.address.as_deref().unwrap_or("missing address"),
                    baddr.port.unwrap_or(9735),
                )
            );
        }
    }

    "No addresses found!".to_owned()
}

async fn gather_closed_channels_data(
    rpc: &mut ClnRpc,
    plugin: Plugin<PluginState>,
    config: &Config,
    now: Instant,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    let mut closed_channels = rpc
        .call_typed(&ListclosedchannelsRequest { id: None })
        .await?
        .closedchannels;
    log::debug!("Listclosedchannels. Total: {}ms", now.elapsed().as_millis());

    closed_channels.sort_by_key(|cc| cc.last_stable_connection);

    if closed_channels.len() > config.closed_channels {
        closed_channels.drain(0..closed_channels.len() - config.closed_channels);
    }

    full_node_data
        .closed_channels
        .reserve(closed_channels.len());
    for channel in closed_channels {
        let total_msat = channel.total_msat.msat();
        let final_to_us_msat = channel.final_to_us_msat.msat();
        if total_msat.checked_sub(final_to_us_msat).is_none() {
            log::warn!(
                "Skipping malformed closed channel {}: final_to_us_msat ({final_to_us_msat}) greater than total_msat ({total_msat})",
                channel.channel_id
            );
            full_node_data.malformed_counts.closed_channels += 1;
            continue;
        }
        let total_sats = rounded_div_u64(total_msat, 1_000);
        let out_sats = rounded_div_u64(final_to_us_msat, 1_000);
        let Some(in_sats) = total_sats.checked_sub(out_sats) else {
            log::warn!(
                "Skipping malformed closed channel {}: out_sats ({out_sats}) greater than total_sats ({total_sats})",
                channel.channel_id
            );
            full_node_data.malformed_counts.closed_channels += 1;
            continue;
        };

        let alias = if let Some(peer_id) = channel.peer_id {
            get_alias(rpc, &plugin, peer_id).await?
        } else {
            MISSING_VALUE.to_owned()
        };

        full_node_data.closed_channels.push(ClosedChannels {
            out_sats,
            in_sats,
            total_sats,
            scid: channel.short_channel_id.map(|s| s.to_string()),
            private: channel.private,
            alias: if config.utf8 {
                alias
            } else {
                alias.replace(|c: char| !c.is_ascii(), "?")
            },
            peer_id: channel.peer_id.map(|p| p.to_string()),
            htlcs_sent: channel.total_htlcs_sent,
            close_cause: channel.close_cause.to_string(),
            last_connect: channel.last_stable_connection,
        });
    }
    log::debug!(
        "Closed channels loop. Total: {}ms",
        now.elapsed().as_millis()
    );

    Ok(())
}

fn format_closed_channels(
    config: &Config,
    full_node_data: &mut FullNodeData,
    fmts: &mut LocaleFormatters,
    out: &mut String,
) -> Result<(), Error> {
    let closed_channels = std::mem::take(&mut full_node_data.closed_channels);
    let count = closed_channels.len();
    let cols = &config.closed_channels_columns;

    let mut rows = Vec::with_capacity(count + 1);
    rows.push(cols.iter().map(|c| Text::new(c.to_string())).collect());

    let mut needs_alias_width = false;

    for mut cc in closed_channels {
        let mut row = Vec::with_capacity(cols.len());
        for col in cols {
            let cell = match col {
                ClosedChannelsColumns::LAST_CONNECT => cc.last_connect.map_or_else(
                    || MISSING_VALUE.to_owned(),
                    |ts| fmts.format_timestamp_or_error(ts),
                ),
                ClosedChannelsColumns::OUT_SATS => fmts.u64_to_sat_string(cc.out_sats),
                ClosedChannelsColumns::IN_SATS => fmts.u64_to_sat_string(cc.in_sats),
                ClosedChannelsColumns::TOTAL_SATS => fmts.u64_to_sat_string(cc.total_sats),
                ClosedChannelsColumns::SCID => {
                    cc.scid.take().unwrap_or_else(|| MISSING_VALUE.to_owned())
                }
                ClosedChannelsColumns::PRIVATE => {
                    if cc.private { "true" } else { "false" }.to_owned()
                }
                ClosedChannelsColumns::ALIAS => apply_cell_width_fast(
                    std::mem::take(&mut cc.alias),
                    config.max_alias_length,
                    &mut needs_alias_width,
                ),
                ClosedChannelsColumns::PEER_ID => cc
                    .peer_id
                    .take()
                    .unwrap_or_else(|| MISSING_VALUE.to_owned()),
                ClosedChannelsColumns::HTLCS_SENT => fmts.u64_to_sat_string(cc.htlcs_sent),
                ClosedChannelsColumns::CLOSE_CAUSE => std::mem::take(&mut cc.close_cause),
            };
            row.push(Text::new(cell));
        }
        rows.push(row);
    }

    let mut closed_chans_table = Builder::from_vec(rows).build();
    config.style.apply(&mut closed_chans_table);

    for (idx, col) in cols.iter().enumerate() {
        if ClosedChannelsColumns::NUMERICAL.contains(col)
            || ClosedChannelsColumns::OPTIONAL_NUMERICAL.contains(col)
        {
            closed_chans_table.with(Modify::new(Columns::one(idx)).with(Alignment::right()));
        } else if matches!(
            col,
            ClosedChannelsColumns::PRIVATE | ClosedChannelsColumns::CLOSE_CAUSE
        ) {
            closed_chans_table.with(Modify::new(Columns::one(idx)).with(Alignment::center()));
        }
        if *col == ClosedChannelsColumns::ALIAS {
            apply_column_width(
                &mut closed_chans_table,
                idx,
                config.max_alias_length,
                needs_alias_width,
            )?;
        }
    }

    closed_chans_table.with(Modify::new(Rows::first()).with(Alignment::center()));

    if full_node_data.malformed_counts.closed_channels > 0 {
        closed_chans_table.with(Panel::footer(malformed_entries_footer(
            full_node_data.malformed_counts.closed_channels,
        )));
        closed_chans_table.with(Modify::new(Rows::last()).with(Alignment::left()));
    }

    write!(
        out,
        "\n\nclosed channels (last {count}/{}):\n",
        config.closed_channels
    )?;
    writeln!(out, "{closed_chans_table}")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use cln_rpc::primitives::ShortChannelId;

    use super::*;

    fn dummy_summary(
        scid_raw: Option<ShortChannelId>,
        ping: Option<u64>,
        uptime: Option<f64>,
    ) -> Summary {
        Summary {
            graph_sats: String::new(),
            out_sats: Some(0),
            in_sats: Some(0),
            total_sats: Some(0),
            scid_raw,
            scid: scid_raw.map_or_else(|| "PENDING".to_owned(), |s| s.to_string()),
            max_htlc: None,
            min_htlc: None,
            flag: "[___]".to_owned(),
            private: false,
            offline: false,
            splicing: false,
            base: None,
            in_base: None,
            ppm: None,
            in_ppm: None,
            alias: String::new(),
            peer_id: PublicKey::from_str(
                "020000000000000000000000000000000000000000000000000000000000000001",
            )
            .unwrap(),
            uptime,
            htlcs: 0,
            state: "OK".to_owned(),
            perc_us: Some(50.0),
            ping,
        }
    }

    #[test]
    fn test_sort_summary_none_always_last() {
        let mut config = Config::new();
        let scid1 = ShortChannelId::from_str("100x1x0").unwrap();
        let scid2 = ShortChannelId::from_str("200x1x0").unwrap();
        let mut rows = vec![
            dummy_summary(None, None, None),
            dummy_summary(Some(scid2), Some(50), Some(90.0)),
            dummy_summary(Some(scid1), Some(10), Some(100.0)),
        ];

        config.sort_by = SummaryColumns::SCID;
        config.sort_reverse = false;
        sort_summary(&config, &mut rows);
        assert_eq!(
            rows.iter().map(|r| r.scid_raw).collect::<Vec<_>>(),
            vec![Some(scid1), Some(scid2), None]
        );

        config.sort_reverse = true;
        sort_summary(&config, &mut rows);
        assert_eq!(
            rows.iter().map(|r| r.scid_raw).collect::<Vec<_>>(),
            vec![Some(scid2), Some(scid1), None]
        );

        config.sort_by = SummaryColumns::PING;
        config.sort_reverse = false;
        sort_summary(&config, &mut rows);
        assert_eq!(
            rows.iter().map(|r| r.ping).collect::<Vec<_>>(),
            vec![Some(10), Some(50), None]
        );

        config.sort_reverse = true;
        sort_summary(&config, &mut rows);
        assert_eq!(
            rows.iter().map(|r| r.ping).collect::<Vec<_>>(),
            vec![Some(50), Some(10), None]
        );

        config.sort_by = SummaryColumns::UPTIME;
        config.sort_reverse = false;
        sort_summary(&config, &mut rows);
        assert_eq!(
            rows.iter().map(|r| r.uptime).collect::<Vec<_>>(),
            vec![Some(90.0), Some(100.0), None]
        );

        config.sort_reverse = true;
        sort_summary(&config, &mut rows);
        assert_eq!(
            rows.iter().map(|r| r.uptime).collect::<Vec<_>>(),
            vec![Some(100.0), Some(90.0), None]
        );
    }

    #[test]
    fn test_owned_json_builders_match_serde() {
        use crate::structs::DescriptionStatus;

        let fw = Forwards {
            received_time: 100,
            resolved_time: 105,
            in_alias: "alice".to_owned(),
            out_alias: "bob".to_owned(),
            in_channel: ShortChannelId::from_str("100x1x0").unwrap(),
            out_channel: ShortChannelId::from_str("101x2x1").unwrap(),
            in_msats: 10_005,
            in_sats: 10,
            out_msats: 10_000,
            out_sats: 10,
            fee_msats: 5,
            fee_sats: 0,
            eff_fee_ppm: 500,
        };
        let expected_fw = serde_json::to_value(vec![&fw]).unwrap();
        assert_eq!(forwards_to_json_value(vec![fw]), expected_fw);

        let pay_full = Pays {
            completed_at: 200,
            payment_hash: "aa".to_owned(),
            msats_requested: Some(5000),
            sats_requested: Some(5),
            msats_sent: 5010,
            sats_sent: 5,
            fee_msats: Some(10),
            fee_sats: Some(0),
            destination: Some("bob".to_owned()),
            description: Some("coffee".to_owned()),
            preimage: "bb".to_owned(),
            description_status: DescriptionStatus::Processed,
        };
        let pay_sparse = Pays {
            completed_at: 201,
            payment_hash: "cc".to_owned(),
            msats_requested: None,
            sats_requested: None,
            msats_sent: 7000,
            sats_sent: 7,
            fee_msats: None,
            fee_sats: None,
            destination: None,
            description: None,
            preimage: String::new(),
            description_status: DescriptionStatus::Processed,
        };
        let expected_pays = serde_json::to_value(vec![&pay_full, &pay_sparse]).unwrap();
        assert_eq!(
            pays_to_json_value(vec![pay_full, pay_sparse]),
            expected_pays
        );

        let inv_with_desc = Invoices {
            paid_at: 300,
            label: "lbl1".to_owned(),
            description: Some("desc".to_owned()),
            msats_received: 9000,
            sats_received: 9,
            payment_hash: "dd".to_owned(),
            preimage: "ee".to_owned(),
            is_hold: false,
        };
        let inv_no_desc = Invoices {
            paid_at: 301,
            label: "lbl2".to_owned(),
            description: None,
            msats_received: 8000,
            sats_received: 8,
            payment_hash: "ff".to_owned(),
            preimage: String::new(),
            is_hold: false,
        };
        let expected_inv = serde_json::to_value(vec![&inv_with_desc, &inv_no_desc]).unwrap();
        assert_eq!(
            invoices_to_json_value(vec![inv_with_desc, inv_no_desc]),
            expected_inv
        );
    }

    #[test]
    fn test_get_addrstr_skips_local_socket_binding() {
        let pubkey = "020000000000000000000000000000000000000000000000000000000000000001";
        let base_info = |binding: serde_json::Value| -> GetinfoResponse {
            serde_json::from_value(json!({
                "id": pubkey,
                "alias": "test",
                "color": "000000",
                "num_peers": 0,
                "num_pending_channels": 0,
                "num_active_channels": 0,
                "num_inactive_channels": 0,
                "version": "v26.06",
                "lightning-dir": "/tmp",
                "blockheight": 1,
                "network": "regtest",
                "fees_collected_msat": 0,
                "address": [],
                "binding": binding,
            }))
            .unwrap()
        };

        let info_mixed = base_info(json!([
            { "type": "local socket", "socket": "/tmp/sock" },
            { "type": "ipv6", "address": "::1", "port": 9736 },
            { "type": "ipv4", "address": "127.0.0.1", "port": 9735 }
        ]));
        assert_eq!(get_addrstr(&info_mixed), format!("{pubkey}@127.0.0.1:9735"));

        let info_socket_only = base_info(json!([
            { "type": "local socket", "socket": "/tmp/sock" }
        ]));
        assert_eq!(get_addrstr(&info_socket_only), "No addresses found!");
    }

    #[test]
    fn test_chan_to_summary_errors_on_balance_exceeding_total() {
        let config = Config::new();
        let chan: ListpeerchannelsChannels = serde_json::from_value(json!({
            "peer_id": "020000000000000000000000000000000000000000000000000000000000000001",
            "peer_connected": true,
            "state": "CHANNELD_NORMAL",
            "opener": "local",
            "features": [],
            "channel_type": { "bits": [], "names": [] },
            "to_us_msat": 2_000_000,
            "total_msat": 1_000_000
        }))
        .unwrap();
        assert!(
            chan_to_summary(&config, &chan, "alice".to_owned(), None, 2_000_000, false).is_err()
        );
    }

    #[test]
    fn test_accumulate_available_msat_checked() {
        let mut avail = 0_u64;
        accumulate_available_msat(&mut avail, 10_000, 1_000, "Available outbound").unwrap();
        assert_eq!(avail, 9_000);

        // Balance at or below reserve contributes nothing without underflowing.
        accumulate_available_msat(&mut avail, 1_000, 1_000, "Available outbound").unwrap();
        accumulate_available_msat(&mut avail, 500, 1_000, "Available outbound").unwrap();
        assert_eq!(avail, 9_000);

        // Overflowing sum returns an explicit error.
        assert!(accumulate_available_msat(&mut avail, u64::MAX, 0, "Available outbound").is_err());
        assert_eq!(avail, 9_000);
    }

    #[test]
    fn test_sum_confirmed_utxos_checked() {
        let mk_output = |status: &str, amount_msat: u64| -> ListfundsOutputs {
            serde_json::from_value(json!({
                "txid": "0000000000000000000000000000000000000000000000000000000000000001",
                "output": 0,
                "amount_msat": amount_msat,
                "scriptpubkey": "00140000000000000000000000000000000000000000",
                "status": status,
                "reserved": false
            }))
            .unwrap()
        };

        let outputs = vec![
            mk_output("confirmed", 10_000),
            mk_output("unconfirmed", 99_999),
            mk_output("confirmed", 25_000),
        ];
        assert_eq!(sum_confirmed_utxos(&outputs).unwrap(), (2, 35_000));

        let overflowing = vec![mk_output("confirmed", u64::MAX), mk_output("confirmed", 1)];
        assert!(sum_confirmed_utxos(&overflowing).is_err());
    }
}
