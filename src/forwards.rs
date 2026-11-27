use std::{
    collections::{BTreeMap, HashSet},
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
        Forwards,
        ForwardsColumns,
        FullNodeData,
        PAGE_SIZE,
        PluginState,
        TableColumn,
    },
    util::{
        accumulate_msat,
        f64_to_u64_trunc,
        feeppm_effective_from_amts,
        get_alias_from_scid,
        rounded_div_u64,
        sort_columns,
        timestamp_to_localized_datetime_string,
        u64_to_sat_string,
    },
};

struct ForwardsAccumulator {
    oldest_updated: u64,
    cutoff_timestamp: u64,
    forwards_map: BTreeMap<u64, Forwards>,
    filtered_set: HashSet<u64>,
}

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

    let chanmap: BTreeMap<ShortChannelId, ListpeerchannelsChannels> = peer_channels
        .iter()
        .filter_map(|s| s.short_channel_id.map(|id| (id, s.clone())))
        .collect();

    let oldest_updated = now_utc;

    let forwards_map: BTreeMap<u64, Forwards> = BTreeMap::new();

    let filtered_set: HashSet<u64> = HashSet::new();

    let mut forwards_acc = ForwardsAccumulator {
        oldest_updated,
        cutoff_timestamp,
        forwards_map,
        filtered_set,
    };

    process_forward_batches(
        &plugin,
        now,
        &mut forwards_acc,
        config,
        rpc,
        &chanmap,
        full_node_data,
    )
    .await?;

    limit_and_sort_forwards_data(forwards_acc, config, full_node_data);

    Ok(())
}

async fn process_forward_batches(
    plugin: &Plugin<PluginState>,
    now: Instant,
    forwards_acc: &mut ForwardsAccumulator,
    config: &Config,
    rpc: &mut ClnRpc,
    chanmap: &BTreeMap<ShortChannelId, ListpeerchannelsChannels>,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    let mut current_index = rpc
        .call_typed(&WaitRequest {
            indexname: WaitIndexname::UPDATED,
            subsystem: WaitSubsystem::FORWARDS,
            nextvalue: 0,
        })
        .await?
        .updated
        .unwrap();

    let Some(first_index) = rpc
        .call_typed(&ListforwardsRequest {
            status: Some(ListforwardsStatus::SETTLED),
            in_channel: None,
            out_channel: None,
            index: Some(ListforwardsIndex::UPDATED),
            start: Some(1),
            limit: Some(1),
        })
        .await?
        .forwards
        .first()
        .and_then(|f| f.updated_index)
    else {
        log::debug!("Current forward index: {current_index}, no settled forwards found");
        return Ok(());
    };
    log::debug!("Current forward index: {current_index}, first index: {first_index}");

    let mut loop_count = 0;

    current_index = current_index.saturating_sub(PAGE_SIZE - 1);
    let mut limit = u32::try_from(PAGE_SIZE)?;

    while forwards_acc.oldest_updated >= forwards_acc.cutoff_timestamp {
        loop_count += 1;

        let settled_forwards = rpc
            .call_typed(&ListforwardsRequest {
                status: Some(ListforwardsStatus::SETTLED),
                in_channel: None,
                out_channel: None,
                index: Some(ListforwardsIndex::UPDATED),
                start: Some(current_index),
                limit: Some(limit),
            })
            .await?
            .forwards;

        build_forwards_table(
            rpc,
            plugin,
            forwards_acc,
            config,
            settled_forwards,
            chanmap,
            full_node_data,
        )
        .await?;

        if current_index <= 1 || current_index <= first_index {
            break;
        }
        limit = u32::min(u32::try_from(PAGE_SIZE)?, u32::try_from(current_index)?);
        current_index = current_index.saturating_sub(PAGE_SIZE);
    }

    log::debug!(
        "Build forwards table in {loop_count} calls. Total: {}ms",
        now.elapsed().as_millis()
    );

    Ok(())
}

fn limit_and_sort_forwards_data(
    forwards_acc: ForwardsAccumulator,
    config: &Config,
    full_node_data: &mut FullNodeData,
) {
    if config.forwards_limit > 0 && forwards_acc.forwards_map.len() > config.forwards_limit {
        full_node_data.forwards = forwards_acc
            .forwards_map
            .into_values()
            .rev()
            .take(config.forwards_limit)
            .rev()
            .collect();
    } else {
        full_node_data.forwards = forwards_acc.forwards_map.into_values().collect();
    }

    full_node_data.forwards.sort_by_key(|x| x.resolved_time);
}

async fn build_forwards_table(
    rpc: &mut ClnRpc,
    plugin: &Plugin<PluginState>,
    forwards_acc: &mut ForwardsAccumulator,
    config: &Config,
    settled_forwards: Vec<ListforwardsForwards>,
    chanmap: &BTreeMap<ShortChannelId, ListpeerchannelsChannels>,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    for forward in settled_forwards.into_iter().rev() {
        let Some(updated_index) = forward.updated_index else {
            continue;
        };

        let received_time = f64_to_u64_trunc(forward.received_time);
        let resolved_time = if let Some(rt) = forward.resolved_time {
            f64_to_u64_trunc(rt)
        } else {
            log::warn!("Settled forward with updated_index:{updated_index} has no resolved time!");
            continue;
        };
        if forwards_acc.forwards_map.contains_key(&updated_index) {
            continue;
        }
        if forwards_acc.filtered_set.contains(&updated_index) {
            continue;
        }
        if resolved_time <= forwards_acc.oldest_updated {
            forwards_acc.oldest_updated = resolved_time;
        }
        if resolved_time >= forwards_acc.cutoff_timestamp {
            full_node_data.totals.forwards.count += 1;

            let in_alias = get_alias_from_scid(forward.in_channel, chanmap, rpc, plugin).await;

            let out_channel = forward.out_channel.unwrap();
            let out_alias = get_alias_from_scid(out_channel, chanmap, rpc, plugin).await;

            let mut should_filter = false;
            if let Some(ff_msat) = config.forwards_filter_amt_msat {
                if forward.in_msat.msat() <= ff_msat {
                    should_filter = true;
                }
            }
            let fee_msats = forward.fee_msat.unwrap().msat();
            if let Some(ff_msat) = config.forwards_filter_fee_msat {
                if fee_msats <= ff_msat {
                    should_filter = true;
                }
            }

            accumulate_msat(
                &mut full_node_data.totals.forwards.amount_in_msat,
                forward.in_msat.msat(),
            );
            let out_msats = forward.out_msat.unwrap().msat();
            accumulate_msat(
                &mut full_node_data.totals.forwards.amount_out_msat,
                out_msats,
            );
            accumulate_msat(&mut full_node_data.totals.forwards.fees_msat, fee_msats);

            if should_filter {
                full_node_data.forwards_filter_stats.amt_sum_msat += Amount::msat(&forward.in_msat);
                full_node_data.forwards_filter_stats.fee_sum_msat += fee_msats;
                full_node_data.forwards_filter_stats.count += 1;
                forwards_acc.filtered_set.insert(updated_index);
            } else {
                forwards_acc.forwards_map.insert(
                    updated_index,
                    Forwards {
                        received_time,
                        resolved_time,
                        in_alias: if config.utf8 {
                            in_alias
                        } else {
                            in_alias.replace(|c: char| !c.is_ascii(), "?")
                        },
                        in_channel: forward.in_channel,
                        out_alias: if config.utf8 {
                            out_alias
                        } else {
                            out_alias.replace(|c: char| !c.is_ascii(), "?")
                        },
                        out_channel,
                        in_msats: Amount::msat(&forward.in_msat),
                        out_msats,
                        fee_msats,
                        in_sats: rounded_div_u64(forward.in_msat.msat(), 1000),
                        out_sats: rounded_div_u64(out_msats, 1_000),
                        fee_sats: rounded_div_u64(fee_msats, 1_000),
                        eff_fee_ppm: feeppm_effective_from_amts(forward.in_msat.msat(), out_msats),
                    },
                );
            }
        }
    }
    Ok(())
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
