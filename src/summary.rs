use std::{
    cmp::Reverse,
    collections::HashMap,
    fmt::Write,
    str::FromStr,
    sync::Arc,
    time::Duration,
};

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
            GetinfoResponse,
            ListfundsOutputsStatus,
            ListfundsResponse,
            ListpeerchannelsChannels,
            ListpeersPeers,
        },
    },
    primitives::{Amount, ChannelState, PublicKey, ShortChannelId},
};
use serde_json::json;
use strum::IntoEnumIterator;
use tabled::{
    Table,
    grid::records::{Records, vec_records::Cell},
    settings::{
        Alignment,
        Format,
        Modify,
        Panel,
        Remove,
        Width,
        location::{ByColumnName, Locator},
        object::{Object, Rows},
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
        FullNodeData,
        GraphCharset,
        MISSING_VALUE,
        NodeSummary,
        PluginState,
        ShortChannelState,
        Summary,
        SummaryColumns,
        TableColumn,
    },
    util::{
        draw_chans_graph,
        format_host_port,
        get_alias,
        is_active_state,
        make_channel_flags,
        make_rpc_path,
        perc_trunc_u64,
        rounded_div_u64,
        sort_columns,
        timestamp_to_localized_datetime_string,
        u64_to_btc_string,
        u64_to_sat_string,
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

    let max_chan_sides: Vec<u64> = peer_channels
        .iter()
        .filter(|channel| !is_chan_filtered(&config, channel))
        .flat_map(|channel| {
            vec![
                Amount::msat(&channel.to_us_msat.unwrap_or(Amount::from_msat(0))),
                Amount::msat(&channel.total_msat.unwrap_or(Amount::from_msat(0))).saturating_sub(
                    Amount::msat(&channel.to_us_msat.unwrap_or(Amount::from_msat(0))),
                ),
            ]
        })
        .collect();
    let graph_max_chan_side_msat = max_chan_sides
        .iter()
        .copied()
        .max()
        .unwrap_or(u64::default());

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
    process_channels_data(
        now,
        peer_channels,
        peers,
        config,
        plugin.clone(),
        full_node_data,
        rpc,
    )
    .await?;
    log::debug!(
        "End of channels table. Total: {}ms",
        now.elapsed().as_millis()
    );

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

fn node_data_to_output(
    now: Instant,
    config: &Config,
    node_data: &mut FullNodeData,
    getinfo: &GetinfoResponse,
    funds: &ListfundsResponse,
) -> Result<serde_json::Value, Error> {
    let addr_str = get_addrstr(getinfo);

    let mut num_utxos: usize = 0;
    let mut utxo_amt: u64 = 0;
    for utxo in &funds.outputs {
        if let ListfundsOutputsStatus::CONFIRMED = utxo.status {
            num_utxos = num_utxos
                .checked_add(1)
                .ok_or_else(|| anyhow!("Confirmed UTXO count overflow"))?;
            utxo_amt = utxo_amt
                .checked_add(Amount::msat(&utxo.amount_msat))
                .ok_or_else(|| anyhow!("Confirmed UTXO amount sum overflow"))?;
        }
    }

    let utxo_amount = format!("{} BTC", u64_to_btc_string(config, utxo_amt)?);
    let avail_out = format!(
        "{} BTC",
        u64_to_btc_string(config, node_data.node_summary.avail_out)?
    );
    let avail_in = format!(
        "{} BTC",
        u64_to_btc_string(config, node_data.node_summary.avail_in)?
    );
    let fees_collected = format!(
        "{} BTC",
        u64_to_btc_string(config, Amount::msat(&getinfo.fees_collected_msat))?
    );

    if config.json {
        Ok(json!({"info":{
            "address":addr_str,
            "num_utxos":num_utxos,
            "utxo_amount": utxo_amount,
            "num_channels":node_data.node_summary.channel_count,
            "num_connected":node_data.node_summary.num_connected,
            "num_gossipers":node_data.node_summary.num_gossipers,
            "avail_out":avail_out,
            "avail_in":avail_in,
            "fees_collected":fees_collected,
        },
        "channels":node_data.channels,
        "closed_channels":node_data.closed_channels,
        "forwards":node_data.forwards,
        "pays":node_data.pays,
        "invoices":node_data.invoices,
        "totals":node_data.totals}))
    } else {
        let mut sumtable = Table::new(&node_data.channels);
        format_summary(config, &mut sumtable)?;
        draw_graph_sats_name(config, &mut sumtable, node_data.graph_max_chan_side_msat)?;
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

        let mut result = sumtable.to_string();
        writeln!(result)?;

        if config.closed_channels > 0 {
            write!(result, "{}", format_closed_channels(config, node_data)?)?;
            log::debug!(
                "Format closed channels. Total: {}ms",
                now.elapsed().as_millis()
            );
        }
        if config.forwards > 0 {
            write!(result, "{}", format_forwards(config, node_data)?)?;
            log::debug!("Format forwards. Total: {}ms", now.elapsed().as_millis());
        }
        if config.pays > 0 {
            write!(result, "{}", format_pays(config, node_data)?)?;
            log::debug!("Format pays. Total: {}ms", now.elapsed().as_millis());
        }
        if config.invoices > 0 {
            write!(result, "{}", format_invoices(config, node_data)?)?;
            log::debug!("Format invoices. Total: {}ms", now.elapsed().as_millis());
        }

        Ok(json!({"format-hint":"simple","result":format!(
            "address={}
num_utxos={}
utxo_amount={}
num_channels={}
num_connected={}
num_gossipers={}
avail_out={}
avail_in={}
fees_collected={}
channels_flags=P:private O:offline S:spliceable
{}",
            addr_str,
            num_utxos,
            utxo_amount,
            node_data.node_summary.channel_count,
            node_data.node_summary.num_connected,
            node_data.node_summary.num_gossipers,
            avail_out,
            avail_in,
            fees_collected,
            result,
        )}))
    }
}

async fn process_channels_data(
    now: Instant,
    peer_channels: &[ListpeerchannelsChannels],
    peers: &[ListpeersPeers],
    config: &Config,
    plugin: Plugin<PluginState>,
    full_node_data: &mut FullNodeData,
    rpc: &mut ClnRpc,
) -> Result<(), Error> {
    full_node_data.node_summary = NodeSummary {
        num_gossipers: peers.iter().filter(|s| s.num_channels == 0).count(),
        ..Default::default()
    };

    let mut channel_map = HashMap::with_capacity(peer_channels.len());
    {
        for (id, chan) in peer_channels.iter().enumerate() {
            if is_chan_filtered(config, chan) {
                full_node_data.node_summary.filter_count += 1;
                continue;
            }
            let alias = get_alias(rpc, &plugin, chan.peer_id).await?;

            let to_us_msat = Amount::msat(
                &chan
                    .to_us_msat
                    .ok_or(anyhow!("Channel with {} has no msats to us!", chan.peer_id))?,
            );
            let total_msat = Amount::msat(&chan.total_msat.ok_or(anyhow!(
                "Channel with {} has no total amount!",
                chan.peer_id
            ))?);
            let our_reserve = Amount::msat(
                &chan
                    .our_reserve_msat
                    .ok_or(anyhow!("Channel with {} has no our_reserve!", chan.peer_id))?,
            );
            let their_reserve = Amount::msat(&chan.their_reserve_msat.ok_or(anyhow!(
                "Channel with {} has no their_reserve!",
                chan.peer_id
            ))?);

            if matches!(
                chan.state,
                ChannelState::CHANNELD_NORMAL | ChannelState::CHANNELD_AWAITING_SPLICE
            ) {
                if our_reserve < to_us_msat {
                    full_node_data.node_summary.avail_out += to_us_msat - our_reserve;
                }
                let to_them_msat = total_msat.checked_sub(to_us_msat).ok_or_else(|| {
                    anyhow!(
                        "Channel with {} has to_us_msat ({to_us_msat}) greater than total_msat ({total_msat})",
                        chan.peer_id
                    )
                })?;
                if their_reserve < to_them_msat {
                    full_node_data.node_summary.avail_in += to_them_msat - their_reserve;
                }
            }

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

            let summary = chan_to_summary(
                config,
                chan,
                alias,
                avail,
                full_node_data.graph_max_chan_side_msat,
                splicing,
            )?;
            channel_map.insert(id, summary);

            if is_active_state(chan) {
                if chan.peer_connected {
                    full_node_data.node_summary.num_connected += 1;
                }
                full_node_data.node_summary.channel_count += 1;
            }
        }
    }
    log::debug!("First summary-loop. Total: {}ms", now.elapsed().as_millis());

    get_pings(plugin.clone(), config, &mut channel_map).await?;
    log::debug!("Got pings. Total: {}ms", now.elapsed().as_millis());

    let mut channel_vec = channel_map.into_values().collect::<Vec<Summary>>();
    sort_summary(config, &mut channel_vec);

    full_node_data.channels = channel_vec;

    Ok(())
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

    let scidsortdummy = ShortChannelId::from_str("999999999x9999x99").unwrap();
    let scid = match chan.short_channel_id {
        Some(scid) => scid,
        None => scidsortdummy,
    };

    let to_us_msat = Amount::msat(
        &chan
            .to_us_msat
            .ok_or(anyhow!("Channel with {} has no msats to us!", chan.peer_id))?,
    );
    let total_msat = Amount::msat(&chan.total_msat.ok_or(anyhow!(
        "Channel with {} has no total amount!",
        chan.peer_id
    ))?);
    let to_them_msat = total_msat.checked_sub(to_us_msat).ok_or_else(|| {
        anyhow!(
            "Channel with {} has to_us_msat ({to_us_msat}) greater than total_msat ({total_msat})",
            chan.peer_id
        )
    })?;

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
        draw_chans_graph(config, to_us_msat, to_them_msat, graph_max_chan_side_msat)
    } else {
        String::new()
    };

    let private = chan.private.unwrap_or(false);

    Ok(Summary {
        graph_sats,
        out_sats: rounded_div_u64(to_us_msat, 1_000),
        in_sats: rounded_div_u64(to_them_msat, 1_000),
        total_sats: rounded_div_u64(total_msat, 1_000),
        scid_raw: scid,
        scid: if scidsortdummy == scid {
            "PENDING".to_owned()
        } else {
            scid.to_string()
        },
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
        perc_us: perc_trunc_u64(to_us_msat, total_msat),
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
        SummaryColumns::OUT_SATS => sort_by_key!(|x: &Summary| x.out_sats),
        SummaryColumns::IN_SATS => sort_by_key!(|x: &Summary| x.in_sats),
        SummaryColumns::TOTAL_SATS => sort_by_key!(|x: &Summary| x.total_sats),
        SummaryColumns::MIN_HTLC => sort_by_opt_key!(|x: &Summary| x.min_htlc),
        SummaryColumns::MAX_HTLC => sort_by_opt_key!(|x: &Summary| x.max_htlc),
        SummaryColumns::FLAG => sort_by_key!(|x: &Summary| x.flag.clone()),
        SummaryColumns::BASE => sort_by_opt_key!(|x: &Summary| x.base),
        SummaryColumns::PPM => sort_by_opt_key!(|x: &Summary| x.ppm),
        SummaryColumns::PEER_ID => sort_by_key!(|x: &Summary| x.peer_id),
        SummaryColumns::HTLCS => sort_by_key!(|x: &Summary| x.htlcs),
        SummaryColumns::STATE => sort_by_key!(|x: &Summary| x.state.clone()),
        SummaryColumns::PING => sort_by_opt_key!(|x: &Summary| x.ping),
        SummaryColumns::SCID | SummaryColumns::GRAPH_SATS => sort_by_key!(|x: &Summary| x.scid_raw),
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
        SummaryColumns::PERC_US => table.sort_by(|a, b| {
            let ord = a
                .perc_us
                .partial_cmp(&b.perc_us)
                .unwrap_or(std::cmp::Ordering::Equal);
            if config.sort_reverse {
                ord.reverse()
            } else {
                ord
            }
        }),
    }
}

#[allow(clippy::too_many_lines)]
fn format_summary(config: &Config, sumtable: &mut Table) -> Result<(), Error> {
    config.style.apply(sumtable);
    for head in SummaryColumns::iter() {
        if !config.columns.contains(&head) {
            sumtable.with(Remove::column(ByColumnName::new(head.to_string())));
        }
    }

    let headers = sumtable
        .get_records()
        .iter_rows()
        .next()
        .unwrap()
        .iter()
        .map(|s| SummaryColumns::parse_column(s.text()).unwrap())
        .collect::<Vec<SummaryColumns>>();
    let records = sumtable.get_records_mut();
    if headers.len() != config.columns.len() {
        return Err(anyhow!(
            "Error formatting channels! Length difference detected: {} {}",
            SummaryColumns::to_list_string(&headers),
            SummaryColumns::to_list_string(&config.columns)
        ));
    }
    sort_columns(records, &headers, &config.columns);

    for numerical in SummaryColumns::NUMERICAL {
        sumtable
            .with(Modify::new(ByColumnName::new(numerical.to_string())).with(Alignment::right()));
        sumtable.with(
            Modify::new(ByColumnName::new(numerical.to_string()).not(Rows::first())).with(
                Format::content(|s| u64_to_sat_string(config, s.parse::<u64>().unwrap()).unwrap()),
            ),
        );
    }

    for opt_num in SummaryColumns::OPTIONAL_NUMERICAL {
        sumtable.with(Modify::new(ByColumnName::new(opt_num.to_string())).with(Alignment::right()));
        sumtable.with(
            Modify::new(ByColumnName::new(opt_num.to_string()).not(Rows::first())).with(
                Format::content(|s| {
                    if let Ok(b) = s.parse::<u64>() {
                        u64_to_sat_string(config, b).unwrap()
                    } else {
                        s.to_owned()
                    }
                }),
            ),
        );
    }

    if config.max_alias_length < 0 {
        sumtable.with(
            Modify::new(ByColumnName::new(SummaryColumns::ALIAS.to_string()).not(Rows::first()))
                .with(
                    Width::wrap(usize::try_from(config.max_alias_length.unsigned_abs())?)
                        .keep_words(true),
                ),
        );
    } else {
        sumtable.with(
            Modify::new(ByColumnName::new(SummaryColumns::ALIAS.to_string()).not(Rows::first()))
                .with(Width::truncate(usize::try_from(config.max_alias_length)?).suffix("[..]")),
        );
    }

    sumtable.with(
        Modify::new(ByColumnName::new(SummaryColumns::FLAG.to_string())).with(Alignment::center()),
    );
    sumtable.with(
        Modify::new(ByColumnName::new(SummaryColumns::HTLCS.to_string())).with(Alignment::right()),
    );
    sumtable.with(
        Modify::new(ByColumnName::new(SummaryColumns::STATE.to_string())).with(Alignment::center()),
    );

    for percent_col in [SummaryColumns::UPTIME, SummaryColumns::PERC_US] {
        sumtable
            .with(Modify::new(ByColumnName::new(percent_col.to_string())).with(Alignment::right()));
        sumtable.with(
            Modify::new(ByColumnName::new(percent_col.to_string()).not(Rows::first())).with(
                Format::content(|s| {
                    let av = s.parse::<f64>().unwrap_or(-1.0);
                    if av < 0.0 {
                        MISSING_VALUE.to_owned()
                    } else if percent_col == SummaryColumns::UPTIME {
                        format!("{}%", av.round())
                    } else {
                        format!("{av:.1}%")
                    }
                }),
            ),
        );
    }

    sumtable.with(Modify::new(Rows::first()).with(Alignment::center()));
    Ok(())
}

fn get_addrstr(getinfo: &GetinfoResponse) -> String {
    let mut address = None;
    if !getinfo.address.is_empty() {
        if getinfo
            .address
            .iter()
            .any(|x| matches!(x.item_type, GetinfoAddressType::IPV4))
        {
            address = Some(
                getinfo
                    .address
                    .iter()
                    .find(|x| matches!(x.item_type, GetinfoAddressType::IPV4))
                    .unwrap()
                    .clone(),
            );
        } else {
            address = Some(getinfo.address.first().unwrap().clone());
        }
    }

    let mut bindaddr = None;
    if address.is_none() {
        if let Some(bind) = &getinfo.binding {
            if !bind.is_empty() {
                bindaddr = Some(bind.first().unwrap().clone());
            }
        }
    }
    match address {
        Some(a) => {
            format!(
                "{}@{}",
                getinfo.id,
                format_host_port(a.address.as_deref().unwrap_or("missing address"), a.port)
            )
        }
        None => match bindaddr {
            Some(baddr) => {
                format!(
                    "{}@{}",
                    getinfo.id,
                    format_host_port(
                        baddr.address.as_deref().unwrap_or("missing address"),
                        baddr.port.unwrap_or(9735),
                    )
                )
            }
            None => "No addresses found!".to_owned(),
        },
    }
}

fn draw_graph_sats_name(
    config: &Config,
    sumtable: &mut Table,
    graph_max_chan_side_msat: u64,
) -> Result<(), Error> {
    let draw_utf8 = GraphCharset::new_utf8();
    let draw_ascii = GraphCharset::new_ascii();
    let draw = if config.utf8 { &draw_utf8 } else { &draw_ascii };
    let btc_str = u64_to_btc_string(config, graph_max_chan_side_msat)?;
    sumtable.with(
        Modify::new(
            ByColumnName::new("GRAPH_SATS").intersect(Locator::by(|n| n.contains("GRAPH_SATS"))),
        )
        .with(format!(
            "{}{:<12} OUT GRAPH_SATS IN {:>14}{}",
            draw.left, btc_str, btc_str, draw.right
        )),
    );
    Ok(())
}

async fn gather_closed_channels_data(
    rpc: &mut ClnRpc,
    plugin: Plugin<PluginState>,
    config: &Config,
    now: Instant,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    let closed_channels = rpc
        .call_typed(&ListclosedchannelsRequest { id: None })
        .await?
        .closedchannels;
    log::debug!("Listclosedchannels. Total: {}ms", now.elapsed().as_millis());

    for channel in closed_channels {
        let total_msat = channel.total_msat.msat();
        let final_to_us_msat = channel.final_to_us_msat.msat();
        if total_msat.checked_sub(final_to_us_msat).is_none() {
            return Err(anyhow!(
                "Closed channel {} has final_to_us_msat ({final_to_us_msat}) greater than total_msat ({total_msat})",
                channel.channel_id
            ));
        }
        let total_sats = rounded_div_u64(total_msat, 1_000);
        let out_sats = rounded_div_u64(final_to_us_msat, 1_000);
        let in_sats = total_sats.checked_sub(out_sats).ok_or_else(|| {
            anyhow!(
                "Closed channel {} has out_sats ({out_sats}) greater than total_sats ({total_sats})",
                channel.channel_id
            )
        })?;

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

    full_node_data
        .closed_channels
        .sort_by_key(|cc| cc.last_connect.unwrap_or(0));

    if full_node_data.closed_channels.len() > config.closed_channels {
        full_node_data
            .closed_channels
            .drain(0..full_node_data.closed_channels.len() - config.closed_channels);
    }

    Ok(())
}

fn format_closed_channels(
    config: &Config,
    full_node_data: &mut FullNodeData,
) -> Result<String, Error> {
    let mut closed_chans_table = Table::new(&full_node_data.closed_channels);
    config.style.apply(&mut closed_chans_table);
    for head in ClosedChannelsColumns::iter() {
        if !config.closed_channels_columns.contains(&head) {
            closed_chans_table.with(Remove::column(ByColumnName::new(head.to_string())));
        }
    }

    let headers = closed_chans_table
        .get_records()
        .iter_rows()
        .next()
        .unwrap()
        .iter()
        .map(|s| ClosedChannelsColumns::parse_column(s.text()).unwrap())
        .collect::<Vec<ClosedChannelsColumns>>();
    let records = closed_chans_table.get_records_mut();
    if headers.len() != config.closed_channels_columns.len() {
        return Err(anyhow!(
            "Error formatting closed channels! Length difference detected: {} {}",
            ClosedChannelsColumns::to_list_string(&headers),
            ClosedChannelsColumns::to_list_string(&config.closed_channels_columns)
        ));
    }
    sort_columns(records, &headers, &config.closed_channels_columns);

    for numerical in ClosedChannelsColumns::NUMERICAL {
        closed_chans_table
            .with(Modify::new(ByColumnName::new(numerical.to_string())).with(Alignment::right()));
        closed_chans_table.with(
            Modify::new(ByColumnName::new(numerical.to_string()).not(Rows::first())).with(
                Format::content(|s| u64_to_sat_string(config, s.parse::<u64>().unwrap()).unwrap()),
            ),
        );
    }

    for opt_num in ClosedChannelsColumns::OPTIONAL_NUMERICAL {
        closed_chans_table
            .with(Modify::new(ByColumnName::new(opt_num.to_string())).with(Alignment::right()));
        closed_chans_table.with(
            Modify::new(ByColumnName::new(opt_num.to_string()).not(Rows::first())).with(
                Format::content(|s| {
                    if let Ok(b) = s.parse::<u64>() {
                        u64_to_sat_string(config, b).unwrap()
                    } else {
                        s.to_owned()
                    }
                }),
            ),
        );
    }

    if config.max_alias_length < 0 {
        closed_chans_table.with(
            Modify::new(
                ByColumnName::new(ClosedChannelsColumns::ALIAS.to_string()).not(Rows::first()),
            )
            .with(
                Width::wrap(usize::try_from(config.max_alias_length.unsigned_abs())?)
                    .keep_words(true),
            ),
        );
    } else {
        closed_chans_table.with(
            Modify::new(
                ByColumnName::new(ClosedChannelsColumns::ALIAS.to_string()).not(Rows::first()),
            )
            .with(Width::truncate(usize::try_from(config.max_alias_length)?).suffix("[..]")),
        );
    }

    closed_chans_table.with(
        Modify::new(ByColumnName::new(
            ClosedChannelsColumns::PRIVATE.to_string(),
        ))
        .with(Alignment::center()),
    );
    closed_chans_table.with(
        Modify::new(ByColumnName::new(
            ClosedChannelsColumns::CLOSE_CAUSE.to_string(),
        ))
        .with(Alignment::center()),
    );
    closed_chans_table.with(
        Modify::new(
            ByColumnName::new(ClosedChannelsColumns::LAST_CONNECT.to_string()).not(Rows::first()),
        )
        .with(Format::content(|timestamp| {
            if let Ok(ts) = timestamp.parse::<u64>() {
                timestamp_to_localized_datetime_string(config, ts).unwrap_or("ERROR".to_owned())
            } else {
                timestamp.to_owned()
            }
        })),
    );

    closed_chans_table.with(Modify::new(Rows::first()).with(Alignment::center()));

    let mut result = format!(
        "\n\nclosed channels (last {}/{}):\n",
        full_node_data.closed_channels.len(),
        config.closed_channels
    );
    writeln!(result, "{closed_chans_table}")?;

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_summary(ping: Option<u64>, uptime: Option<f64>) -> Summary {
        Summary {
            graph_sats: String::new(),
            out_sats: 0,
            in_sats: 0,
            total_sats: 0,
            scid_raw: ShortChannelId::from_str("1x1x1").unwrap(),
            scid: "1x1x1".to_owned(),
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
            perc_us: 50.0,
            ping,
        }
    }

    #[test]
    fn test_sort_summary_none_always_last() {
        let mut config = Config::new();
        let mut rows = vec![
            dummy_summary(None, None),
            dummy_summary(Some(50), Some(90.0)),
            dummy_summary(Some(10), Some(100.0)),
        ];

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
}
