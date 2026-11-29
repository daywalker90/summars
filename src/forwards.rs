use std::{
    collections::{HashMap, VecDeque},
    fmt::Write,
};

use anyhow::{Error, anyhow};
use chrono::Utc;
use cln_plugin::Plugin;
use cln_rpc::{
    ClnRpc,
    model::{
        requests::{
            ListforwardsIndex,
            ListforwardsRequest,
            ListforwardsStatus,
            WaitIndexname,
            WaitRequest,
            WaitSubsystem,
        },
        responses::{ListforwardsForwards, ListpeerchannelsChannels},
    },
    primitives::{Amount, ShortChannelId},
};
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
        location::ByColumnName,
        object::{Object, Rows},
    },
};
use tokio::time::Instant;

use crate::{
    structs::{
        Config,
        FETCH_PAGE_SIZE,
        Forwards,
        ForwardsColumns,
        FullNodeData,
        NO_ALIAS_SET,
        NODE_GOSSIP_MISS,
        PAGE_SIZE,
        PluginState,
        TableColumn,
    },
    util::{
        accumulate_msat,
        f64_to_u64_trunc,
        feeppm_effective_from_amts,
        get_alias,
        rounded_div_u64,
        sort_columns,
        timestamp_to_localized_datetime_string,
        u64_to_sat_string,
    },
};

pub async fn gather_forwards_data(
    rpc: &mut ClnRpc,
    peer_channels: &[ListpeerchannelsChannels],
    plugin: Plugin<PluginState>,
    config: &Config,
    now: Instant,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    let now_utc = u64::try_from(Utc::now().timestamp())
        .map_err(|_| anyhow!("System clock is before Unix epoch"))?;
    let config_forwards_sec = config
        .forwards
        .checked_mul(60 * 60)
        .ok_or_else(|| anyhow!("summars-forwards overflow: `{}` hours", config.forwards))?;
    let cutoff_timestamp = now_utc.checked_sub(config_forwards_sec).ok_or_else(|| {
        anyhow!(
            "summars-forwards (`{}` hours) exceeds current Unix timestamp ({now_utc}s)",
            config.forwards
        )
    })?;

    let max_index = rpc
        .call_typed(&WaitRequest {
            indexname: WaitIndexname::UPDATED,
            subsystem: WaitSubsystem::FORWARDS,
            nextvalue: 0,
        })
        .await?
        .updated
        .unwrap_or(0);
    if max_index == 0 {
        log::debug!("Current forward index: 0, no settled forwards found");
        return Ok(());
    }

    let scid_aliases = build_scid_alias_map(peer_channels, rpc, &plugin, config.utf8).await;

    // Fast path: fetch the last PAGE_SIZE indexes first (covers small nodes and
    // recent-window queries in 2 RPCs total).
    let mut rpc_calls: usize = 1;
    let tail_start = max_index.saturating_sub(PAGE_SIZE - 1).max(1);
    let tail_batch = rpc
        .call_typed(&ListforwardsRequest {
            status: Some(ListforwardsStatus::SETTLED),
            in_channel: None,
            out_channel: None,
            index: Some(ListforwardsIndex::UPDATED),
            start: Some(tail_start),
            limit: Some(u32::try_from(PAGE_SIZE)?),
        })
        .await?
        .forwards;

    let mut tail_reached_cutoff = false;
    let mut tail_rows: VecDeque<Forwards> = VecDeque::new();
    for forward in tail_batch {
        let Some(updated_index) = forward.updated_index else {
            continue;
        };
        let Some(rt) = forward.resolved_time else {
            log::warn!("Settled forward with updated_index:{updated_index} has no resolved time!");
            continue;
        };
        let resolved_time = f64_to_u64_trunc(rt);
        if resolved_time < cutoff_timestamp {
            tail_reached_cutoff = true;
            continue;
        }
        process_forward(
            &forward,
            resolved_time,
            config,
            &scid_aliases,
            full_node_data,
            Some((&mut tail_rows, config.forwards_limit)),
        );
    }

    let mut prefix_rows: VecDeque<Forwards> = VecDeque::new();
    if tail_start > 1 && !tail_reached_cutoff {
        if let Some(start_idx) =
            find_forward_cutoff_index(rpc, tail_start, cutoff_timestamp, &mut rpc_calls).await?
        {
            let prefix_limit = if config.forwards_limit > 0 {
                Some(config.forwards_limit.saturating_sub(tail_rows.len()))
            } else {
                None
            };
            let totals_only = prefix_limit == Some(0);
            let page_limit = u32::try_from(FETCH_PAGE_SIZE)?;
            let page_len_usize = usize::try_from(FETCH_PAGE_SIZE)?;
            let mut cursor = start_idx;

            while cursor < tail_start {
                rpc_calls += 1;
                let batch = rpc
                    .call_typed(&ListforwardsRequest {
                        status: Some(ListforwardsStatus::SETTLED),
                        in_channel: None,
                        out_channel: None,
                        index: Some(ListforwardsIndex::UPDATED),
                        start: Some(cursor),
                        limit: Some(page_limit),
                    })
                    .await?
                    .forwards;
                if batch.is_empty() {
                    break;
                }
                let batch_len = batch.len();
                let mut last_idx = cursor;
                let mut hit_tail = false;
                let cap = prefix_limit.unwrap_or(0);
                for forward in batch {
                    let Some(idx) = forward.updated_index else {
                        continue;
                    };
                    last_idx = idx;
                    if idx >= tail_start {
                        hit_tail = true;
                        break;
                    }
                    let Some(rt) = forward.resolved_time else {
                        log::warn!(
                            "Settled forward with updated_index:{idx} has no resolved time!"
                        );
                        continue;
                    };
                    let resolved_time = f64_to_u64_trunc(rt);
                    if resolved_time < cutoff_timestamp {
                        continue;
                    }
                    process_forward(
                        &forward,
                        resolved_time,
                        config,
                        &scid_aliases,
                        full_node_data,
                        if totals_only {
                            None
                        } else {
                            Some((&mut prefix_rows, cap))
                        },
                    );
                }
                if hit_tail || batch_len < page_len_usize {
                    break;
                }
                cursor = last_idx + 1;
            }
        }
    }

    log::debug!(
        "Build forwards table in {rpc_calls} calls. Total: {}ms",
        now.elapsed().as_millis()
    );

    let mut combined = Vec::with_capacity(prefix_rows.len() + tail_rows.len());
    combined.extend(prefix_rows);
    combined.extend(tail_rows);
    combined.sort_by_key(|x| x.resolved_time);
    full_node_data.forwards = combined;

    Ok(())
}

async fn build_scid_alias_map(
    peer_channels: &[ListpeerchannelsChannels],
    rpc: &mut ClnRpc,
    plugin: &Plugin<PluginState>,
    utf8: bool,
) -> HashMap<ShortChannelId, String> {
    let mut map = HashMap::with_capacity(peer_channels.len());
    for chan in peer_channels {
        let Some(scid) = chan.short_channel_id else {
            continue;
        };
        let resolved = match get_alias(rpc, plugin, chan.peer_id).await {
            Ok(alias) if alias != NO_ALIAS_SET && alias != NODE_GOSSIP_MISS => {
                if utf8 {
                    alias
                } else {
                    alias.replace(|c: char| !c.is_ascii(), "?")
                }
            }
            _ => scid.to_string(),
        };
        map.insert(scid, resolved);
    }
    map
}

/// Locate the earliest `updated_index < tail_start` whose settled forward is
/// near or at `cutoff_timestamp`, skipping arbitrary failed-forward gaps via
/// exponential backward probing + binary search (`limit = 1`).
async fn find_forward_cutoff_index(
    rpc: &mut ClnRpc,
    tail_start: u64,
    cutoff_timestamp: u64,
    rpc_calls: &mut usize,
) -> Result<Option<u64>, Error> {
    let mut hi_in = tail_start;
    let mut step: u64 = PAGE_SIZE * 2;
    let mut probe_base = tail_start;

    let mut lo_old = loop {
        let probe = probe_base.saturating_sub(step).max(1);
        *rpc_calls += 1;
        let first = rpc
            .call_typed(&ListforwardsRequest {
                status: Some(ListforwardsStatus::SETTLED),
                in_channel: None,
                out_channel: None,
                index: Some(ListforwardsIndex::UPDATED),
                start: Some(probe),
                limit: Some(1),
            })
            .await?
            .forwards
            .into_iter()
            .next();

        match first.and_then(|f| {
            f.updated_index
                .map(|idx| (idx, f.resolved_time.map(f64_to_u64_trunc)))
        }) {
            None => {
                hi_in = probe;
                if probe == 1 {
                    return Ok(None);
                }
                probe_base = probe;
                step = step.saturating_mul(2);
            }
            Some((idx, _)) if idx >= hi_in => {
                hi_in = probe;
                if probe == 1 {
                    return Ok(None);
                }
                probe_base = probe;
                step = step.saturating_mul(2);
            }
            Some((idx, Some(ts))) if ts < cutoff_timestamp => {
                break idx;
            }
            Some((idx, _)) => {
                hi_in = idx;
                if probe == 1 {
                    return Ok(Some(idx));
                }
                probe_base = probe;
                step = step.saturating_mul(2);
            }
        }
    };

    while hi_in.saturating_sub(lo_old) > PAGE_SIZE {
        let mid = lo_old + (hi_in - lo_old) / 2;
        *rpc_calls += 1;
        let first = rpc
            .call_typed(&ListforwardsRequest {
                status: Some(ListforwardsStatus::SETTLED),
                in_channel: None,
                out_channel: None,
                index: Some(ListforwardsIndex::UPDATED),
                start: Some(mid),
                limit: Some(1),
            })
            .await?
            .forwards
            .into_iter()
            .next();

        match first.and_then(|f| {
            f.updated_index
                .map(|idx| (idx, f.resolved_time.map(f64_to_u64_trunc)))
        }) {
            None => hi_in = mid,
            Some((idx, _)) if idx >= hi_in => hi_in = mid,
            Some((idx, Some(ts))) if ts < cutoff_timestamp => lo_old = idx,
            Some((idx, _)) => hi_in = idx,
        }
    }

    Ok(Some(lo_old + 1))
}

fn process_forward(
    forward: &ListforwardsForwards,
    resolved_time: u64,
    config: &Config,
    scid_aliases: &HashMap<ShortChannelId, String>,
    full_node_data: &mut FullNodeData,
    rows_target: Option<(&mut VecDeque<Forwards>, usize)>,
) {
    let in_msats = Amount::msat(&forward.in_msat);
    let out_msats = forward.out_msat.unwrap().msat();
    let fee_msats = forward.fee_msat.unwrap().msat();

    full_node_data.totals.forwards.count += 1;
    accumulate_msat(&mut full_node_data.totals.forwards.amount_in_msat, in_msats);
    accumulate_msat(
        &mut full_node_data.totals.forwards.amount_out_msat,
        out_msats,
    );
    accumulate_msat(&mut full_node_data.totals.forwards.fees_msat, fee_msats);

    let mut should_filter = false;
    if let Some(ff_msat) = config.forwards_filter_amt_msat {
        if in_msats <= ff_msat {
            should_filter = true;
        }
    }
    if let Some(ff_msat) = config.forwards_filter_fee_msat {
        if fee_msats <= ff_msat {
            should_filter = true;
        }
    }

    if should_filter {
        full_node_data.forwards_filter_stats.amt_sum_msat += in_msats;
        full_node_data.forwards_filter_stats.fee_sum_msat += fee_msats;
        full_node_data.forwards_filter_stats.count += 1;
        return;
    }

    let Some((rows, row_cap)) = rows_target else {
        return;
    };

    let out_channel = forward.out_channel.unwrap();
    let in_alias = scid_aliases
        .get(&forward.in_channel)
        .cloned()
        .unwrap_or_else(|| forward.in_channel.to_string());
    let out_alias = scid_aliases
        .get(&out_channel)
        .cloned()
        .unwrap_or_else(|| out_channel.to_string());

    let item = Forwards {
        received_time: f64_to_u64_trunc(forward.received_time),
        resolved_time,
        in_alias,
        in_channel: forward.in_channel,
        out_alias,
        out_channel,
        in_msats,
        out_msats,
        fee_msats,
        in_sats: rounded_div_u64(in_msats, 1_000),
        out_sats: rounded_div_u64(out_msats, 1_000),
        fee_sats: rounded_div_u64(fee_msats, 1_000),
        eff_fee_ppm: feeppm_effective_from_amts(in_msats, out_msats),
    };

    if row_cap > 0 && rows.len() == row_cap {
        rows.pop_front();
    }
    rows.push_back(item);
}

#[allow(clippy::too_many_lines)]
pub fn format_forwards(
    config: &Config,
    full_node_data: &mut FullNodeData,
) -> Result<String, Error> {
    let count = full_node_data.forwards.len();
    let mut fwtable = Table::new(&full_node_data.forwards);
    config.flow_style.apply(&mut fwtable);
    for head in ForwardsColumns::iter() {
        if !config.forwards_columns.contains(&head) {
            fwtable.with(Remove::column(ByColumnName::new(head.to_string())));
        }
    }
    let headers = fwtable
        .get_records()
        .iter_rows()
        .next()
        .unwrap()
        .iter()
        .map(|s| ForwardsColumns::parse_column(s.text()).unwrap())
        .collect::<Vec<ForwardsColumns>>();
    let records = fwtable.get_records_mut();
    if headers.len() != config.forwards_columns.len() {
        return Err(anyhow!(
            "Error formatting forwards! Length difference detected: {} {}",
            ForwardsColumns::to_list_string(&headers),
            ForwardsColumns::to_list_string(&config.forwards_columns)
        ));
    }
    sort_columns(records, &headers, &config.forwards_columns);

    for numerical in ForwardsColumns::NUMERICAL {
        fwtable
            .with(Modify::new(ByColumnName::new(numerical.to_string())).with(Alignment::right()));
        fwtable.with(
            Modify::new(ByColumnName::new(numerical.to_string()).not(Rows::first())).with(
                Format::content(|s| u64_to_sat_string(config, s.parse::<u64>().unwrap()).unwrap()),
            ),
        );
    }

    if config.max_alias_length < 0 {
        fwtable.with(
            Modify::new(
                ByColumnName::new(ForwardsColumns::in_alias.to_string()).not(Rows::first()),
            )
            .with(
                Width::wrap(usize::try_from(config.max_alias_length.unsigned_abs())?)
                    .keep_words(true),
            ),
        );
    } else {
        fwtable.with(
            Modify::new(
                ByColumnName::new(ForwardsColumns::in_alias.to_string()).not(Rows::first()),
            )
            .with(Width::truncate(usize::try_from(config.max_alias_length)?).suffix("[..]")),
        );
    }

    if config.max_alias_length < 0 {
        fwtable.with(
            Modify::new(
                ByColumnName::new(ForwardsColumns::out_alias.to_string()).not(Rows::first()),
            )
            .with(
                Width::wrap(usize::try_from(config.max_alias_length.unsigned_abs())?)
                    .keep_words(true),
            ),
        );
    } else {
        fwtable.with(
            Modify::new(
                ByColumnName::new(ForwardsColumns::out_alias.to_string()).not(Rows::first()),
            )
            .with(Width::truncate(usize::try_from(config.max_alias_length)?).suffix("[..]")),
        );
    }

    fwtable.with(
        Modify::new(
            ByColumnName::new(ForwardsColumns::received_time.to_string()).not(Rows::first()),
        )
        .with(Format::content(|timestamp| {
            timestamp_to_localized_datetime_string(config, timestamp.parse::<u64>().unwrap())
                .unwrap_or("ERROR".to_owned())
        })),
    );
    fwtable.with(
        Modify::new(
            ByColumnName::new(ForwardsColumns::resolved_time.to_string()).not(Rows::first()),
        )
        .with(Format::content(|timestamp| {
            timestamp_to_localized_datetime_string(config, timestamp.parse::<u64>().unwrap())
                .unwrap_or("ERROR".to_owned())
        })),
    );

    fwtable.with(Modify::new(Rows::first()).with(Alignment::center()));

    if full_node_data.forwards_filter_stats.count > 0 {
        let filter_sum_result = format!(
            "\nFiltered {} forward{} with {} sats routed and {} msat fees.",
            full_node_data.forwards_filter_stats.count,
            if full_node_data.forwards_filter_stats.count == 1 {
                ""
            } else {
                "s"
            },
            u64_to_sat_string(
                config,
                rounded_div_u64(full_node_data.forwards_filter_stats.amt_sum_msat, 1_000)
            )?,
            u64_to_sat_string(config, full_node_data.forwards_filter_stats.fee_sum_msat)?,
        );
        fwtable.with(Panel::footer(filter_sum_result));
    }
    if let Some(forwards_amount_in_msat) = full_node_data.totals.forwards.amount_in_msat {
        let forwards_totals = format!(
            "\nTotal of {} forwards in the last {}h: {} in_sats {} out_sats {} fee_sats",
            full_node_data.totals.forwards.count,
            config.forwards,
            u64_to_sat_string(config, rounded_div_u64(forwards_amount_in_msat, 1000))?,
            u64_to_sat_string(
                config,
                rounded_div_u64(
                    full_node_data.totals.forwards.amount_out_msat.unwrap(),
                    1000
                )
            )?,
            u64_to_sat_string(
                config,
                rounded_div_u64(full_node_data.totals.forwards.fees_msat.unwrap(), 1000)
            )?
        );
        fwtable.with(Panel::footer(forwards_totals));
    }

    let mut result = format!(
        "\n\nforwards (last {}h, limit: {}):\n",
        config.forwards,
        if config.forwards_limit > 0 {
            format!("{}/{}", count, config.forwards_limit)
        } else {
            "off".to_owned()
        }
    );
    writeln!(result, "{fwtable}")?;

    Ok(result)
}
