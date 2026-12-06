use std::{
    collections::{HashMap, VecDeque},
    fmt::Write,
};

use anyhow::{Error, anyhow};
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
use tabled::{
    builder::Builder,
    grid::records::vec_records::Text,
    settings::{
        Alignment,
        Modify,
        Panel,
        object::{Columns, Rows},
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
        MISSING_VALUE,
        NO_ALIAS_SET,
        NODE_GOSSIP_MISS,
        Opt,
        PAGE_SIZE,
        PluginState,
        TableColumn,
    },
    util::{
        CutoffProbe,
        LocaleFormatters,
        accumulate_msat,
        apply_cell_width_fast,
        apply_column_width,
        current_cutoff_timestamp,
        f64_to_u64_trunc,
        feeppm_effective_from_amts,
        find_cutoff_index,
        get_alias,
        malformed_entries_footer,
        rounded_div_u64,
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
    let cutoff_timestamp = current_cutoff_timestamp(config.forwards, Opt::Forwards.as_key())?;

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
            log::warn!(
                "Skipping malformed settled forward with updated_index:{updated_index}: missing resolved_time"
            );
            full_node_data.malformed_counts.forwards += 1;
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
        )?;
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
                            "Skipping malformed settled forward with updated_index:{idx}: missing resolved_time"
                        );
                        full_node_data.malformed_counts.forwards += 1;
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
                    )?;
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
        let Some(scid) = chan
            .short_channel_id
            .or_else(|| chan.alias.as_ref().and_then(|a| a.local))
        else {
            continue;
        };
        let alias = match get_alias(rpc, plugin, chan.peer_id).await {
            Ok(alias) => alias,
            Err(e) => {
                log::warn!(
                    "Could not resolve alias for peer {} (scid {scid}): {e}",
                    chan.peer_id
                );
                continue;
            }
        };
        if alias == NO_ALIAS_SET || alias == NODE_GOSSIP_MISS {
            continue;
        }
        let resolved = if utf8 {
            alias
        } else {
            alias.replace(|c: char| !c.is_ascii(), "?")
        };
        map.insert(scid, resolved);
    }
    map
}

struct ForwardCutoffProbe<'a>(&'a mut ClnRpc);

impl CutoffProbe for ForwardCutoffProbe<'_> {
    async fn probe_first(&mut self, start: u64) -> Result<Option<(u64, Option<u64>)>, Error> {
        let first = self
            .0
            .call_typed(&ListforwardsRequest {
                status: Some(ListforwardsStatus::SETTLED),
                in_channel: None,
                out_channel: None,
                index: Some(ListforwardsIndex::UPDATED),
                start: Some(start),
                limit: Some(1),
            })
            .await?
            .forwards
            .into_iter()
            .next();
        Ok(first.and_then(|f| {
            f.updated_index
                .map(|idx| (idx, f.resolved_time.map(f64_to_u64_trunc)))
        }))
    }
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
    let mut probe = ForwardCutoffProbe(rpc);
    find_cutoff_index(
        &mut probe,
        tail_start,
        cutoff_timestamp,
        PAGE_SIZE,
        rpc_calls,
    )
    .await
}

fn process_forward(
    forward: &ListforwardsForwards,
    resolved_time: u64,
    config: &Config,
    scid_aliases: &HashMap<ShortChannelId, String>,
    full_node_data: &mut FullNodeData,
    rows_target: Option<(&mut VecDeque<Forwards>, usize)>,
) -> Result<(), Error> {
    let in_msats = Amount::msat(&forward.in_msat);
    let (Some(out_msat), Some(fee_msat), Some(out_channel)) =
        (forward.out_msat, forward.fee_msat, forward.out_channel)
    else {
        log::warn!(
            "Skipping malformed settled forward with updated_index:{:?}: missing out_msat, fee_msat, or out_channel",
            forward.updated_index
        );
        full_node_data.malformed_counts.forwards += 1;
        return Ok(());
    };
    let out_msats = out_msat.msat();
    let fee_msats = fee_msat.msat();
    let eff_fee_ppm = match feeppm_effective_from_amts(in_msats, out_msats) {
        Ok(ppm) => ppm,
        Err(e) => {
            log::warn!(
                "Skipping malformed settled forward with updated_index:{:?}: {e}",
                forward.updated_index
            );
            full_node_data.malformed_counts.forwards += 1;
            return Ok(());
        }
    };

    accumulate_msat(&mut full_node_data.totals.forwards.amount_in_msat, in_msats)?;
    accumulate_msat(
        &mut full_node_data.totals.forwards.amount_out_msat,
        out_msats,
    )?;
    accumulate_msat(&mut full_node_data.totals.forwards.fees_msat, fee_msats)?;
    full_node_data.totals.forwards.count = full_node_data
        .totals
        .forwards
        .count
        .checked_add(1)
        .ok_or_else(|| anyhow!("Forwards total count overflow"))?;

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
        full_node_data.forwards_filter_stats.amt_sum_msat = full_node_data
            .forwards_filter_stats
            .amt_sum_msat
            .checked_add(in_msats)
            .ok_or_else(|| anyhow!("Filtered forwards amount sum overflow"))?;
        full_node_data.forwards_filter_stats.fee_sum_msat = full_node_data
            .forwards_filter_stats
            .fee_sum_msat
            .checked_add(fee_msats)
            .ok_or_else(|| anyhow!("Filtered forwards fee sum overflow"))?;
        full_node_data.forwards_filter_stats.count = full_node_data
            .forwards_filter_stats
            .count
            .checked_add(1)
            .ok_or_else(|| anyhow!("Filtered forwards count overflow"))?;
        return Ok(());
    }

    let Some((rows, row_cap)) = rows_target else {
        return Ok(());
    };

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
        eff_fee_ppm,
    };

    if row_cap > 0 && rows.len() == row_cap {
        rows.pop_front();
    }
    rows.push_back(item);
    Ok(())
}

#[allow(clippy::too_many_lines)]
pub fn format_forwards(
    config: &Config,
    full_node_data: &mut FullNodeData,
    fmts: &mut LocaleFormatters,
    out: &mut String,
) -> Result<(), Error> {
    let forwards = std::mem::take(&mut full_node_data.forwards);
    let count = forwards.len();
    let cols = &config.forwards_columns;

    let mut rows = Vec::with_capacity(count + 1);
    rows.push(cols.iter().map(|c| Text::new(c.to_string())).collect());

    let mut needs_in_alias_width = false;
    let mut needs_out_alias_width = false;

    for mut fw in forwards {
        let mut row = Vec::with_capacity(cols.len());
        for col in cols {
            let cell = match col {
                ForwardsColumns::received_time => fmts.format_timestamp_or_error(fw.received_time),
                ForwardsColumns::resolved_time => fmts.format_timestamp_or_error(fw.resolved_time),
                ForwardsColumns::in_alias => apply_cell_width_fast(
                    std::mem::take(&mut fw.in_alias),
                    config.max_alias_length,
                    &mut needs_in_alias_width,
                ),
                ForwardsColumns::out_alias => apply_cell_width_fast(
                    std::mem::take(&mut fw.out_alias),
                    config.max_alias_length,
                    &mut needs_out_alias_width,
                ),
                ForwardsColumns::in_channel => fw.in_channel.to_string(),
                ForwardsColumns::out_channel => fw.out_channel.to_string(),
                ForwardsColumns::in_msats => fmts.u64_to_sat_string(fw.in_msats),
                ForwardsColumns::out_msats => fmts.u64_to_sat_string(fw.out_msats),
                ForwardsColumns::in_sats => fmts.u64_to_sat_string(fw.in_sats),
                ForwardsColumns::out_sats => fmts.u64_to_sat_string(fw.out_sats),
                ForwardsColumns::fee_msats => fmts.u64_to_sat_string(fw.fee_msats),
                ForwardsColumns::fee_sats => fmts.u64_to_sat_string(fw.fee_sats),
                ForwardsColumns::eff_fee_ppm => fmts.u64_to_sat_string(u64::from(fw.eff_fee_ppm)),
            };
            row.push(Text::new(cell));
        }
        rows.push(row);
    }

    let mut fwtable = Builder::from_vec(rows).build();
    config.flow_style.apply(&mut fwtable);

    for (idx, col) in cols.iter().enumerate() {
        if ForwardsColumns::NUMERICAL.contains(col)
            || ForwardsColumns::OPTIONAL_NUMERICAL.contains(col)
        {
            fwtable.with(Modify::new(Columns::one(idx)).with(Alignment::right()));
        }
        match col {
            ForwardsColumns::in_alias => {
                apply_column_width(
                    &mut fwtable,
                    idx,
                    config.max_alias_length,
                    needs_in_alias_width,
                )?;
            }
            ForwardsColumns::out_alias => {
                apply_column_width(
                    &mut fwtable,
                    idx,
                    config.max_alias_length,
                    needs_out_alias_width,
                )?;
            }
            _ => {}
        }
    }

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
            fmts.u64_to_sat_string(rounded_div_u64(
                full_node_data.forwards_filter_stats.amt_sum_msat,
                1_000,
            )),
            fmts.u64_to_sat_string(full_node_data.forwards_filter_stats.fee_sum_msat),
        );
        fwtable.with(Panel::footer(filter_sum_result));
    }
    if let Some(forwards_amount_in_msat) = full_node_data.totals.forwards.amount_in_msat {
        let forwards_totals = format!(
            "\nTotal of {} forwards in the last {}h: {} in_sats {} out_sats {} fee_sats",
            full_node_data.totals.forwards.count,
            config.forwards,
            fmts.u64_to_sat_string(rounded_div_u64(forwards_amount_in_msat, 1000)),
            full_node_data.totals.forwards.amount_out_msat.map_or_else(
                || MISSING_VALUE.to_owned(),
                |amt| fmts.u64_to_sat_string(rounded_div_u64(amt, 1000)),
            ),
            full_node_data.totals.forwards.fees_msat.map_or_else(
                || MISSING_VALUE.to_owned(),
                |fee| fmts.u64_to_sat_string(rounded_div_u64(fee, 1000)),
            ),
        );
        fwtable.with(Panel::footer(forwards_totals));
    }

    if full_node_data.malformed_counts.forwards > 0 {
        fwtable.with(Panel::footer(malformed_entries_footer(
            full_node_data.malformed_counts.forwards,
        )));
        fwtable.with(Modify::new(Rows::last()).with(Alignment::left()));
    }

    write!(
        out,
        "\n\nforwards (last {}h, limit: {}):\n",
        config.forwards,
        if config.forwards_limit > 0 {
            format!("{}/{}", count, config.forwards_limit)
        } else {
            "off".to_owned()
        }
    )?;
    writeln!(out, "{fwtable}")?;

    Ok(())
}
