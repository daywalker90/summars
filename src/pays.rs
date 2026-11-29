use std::{
    collections::{HashMap, VecDeque},
    fmt::Write as _,
    str::FromStr,
};

use anyhow::{Error, anyhow};
use chrono::Utc;
use cln_plugin::Plugin;
use cln_rpc::{
    ClnRpc,
    model::{
        requests::{
            DecodeRequest,
            ListpaysIndex,
            ListpaysRequest,
            ListpaysStatus,
            WaitIndexname,
            WaitRequest,
            WaitSubsystem,
        },
        responses::ListpaysPays,
    },
    primitives::{Amount, PublicKey},
};
use lightning_invoice::Bolt11Invoice;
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
        DescriptionStatus,
        FETCH_PAGE_SIZE,
        FullNodeData,
        MISSING_VALUE,
        NO_ALIAS_SET,
        NODE_GOSSIP_MISS,
        PAGE_SIZE,
        Pays,
        PaysColumns,
        PluginState,
        TableColumn,
    },
    util::{
        LocaleFormatters,
        accumulate_msat,
        apply_cell_width_fast,
        apply_column_width,
        get_alias,
        hex_encode,
        replace_escaping_chars_owned,
        rounded_div_u64,
    },
};

fn format_pay_alias(alias: &str, pk: PublicKey, utf8: bool) -> String {
    if alias == NODE_GOSSIP_MISS || alias == NO_ALIAS_SET {
        pk.to_string()
    } else if utf8 {
        alias.to_owned()
    } else {
        alias.replace(|c: char| !c.is_ascii(), "?")
    }
}

fn build_pay_alias_cache(plugin: &Plugin<PluginState>, utf8: bool) -> HashMap<PublicKey, String> {
    let alias_map = plugin.state().alias_map.lock();
    alias_map
        .iter()
        .map(|(&pk, alias)| (pk, format_pay_alias(alias, pk, utf8)))
        .collect()
}

pub async fn gather_pays_data(
    rpc: &mut ClnRpc,
    plugin: Plugin<PluginState>,
    config: &Config,
    now: Instant,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    let now_utc = u64::try_from(Utc::now().timestamp())
        .map_err(|_| anyhow!("System clock is before Unix epoch"))?;
    let config_pays_sec = config
        .pays
        .checked_mul(60 * 60)
        .ok_or_else(|| anyhow!("summars-pays overflow: `{}` hours", config.pays))?;
    let cutoff_timestamp = now_utc.checked_sub(config_pays_sec).ok_or_else(|| {
        anyhow!(
            "summars-pays (`{}` hours) exceeds current Unix timestamp ({now_utc}s)",
            config.pays
        )
    })?;
    let description_wanted = config.pays_columns.contains(&PaysColumns::description) || config.json;
    let preimage_wanted = config.pays_columns.contains(&PaysColumns::preimage) || config.json;

    let max_index = rpc
        .call_typed(&WaitRequest {
            indexname: WaitIndexname::UPDATED,
            subsystem: WaitSubsystem::SENDPAYS,
            nextvalue: 0,
        })
        .await?
        .updated
        .unwrap_or(0);
    if max_index == 0 {
        log::debug!("Current pays index: 0, no completed pays found");
        return Ok(());
    }

    let mut alias_cache = build_pay_alias_cache(&plugin, config.utf8);
    let mut rpc_calls: usize = 1;
    let tail_start = max_index.saturating_sub(PAGE_SIZE - 1).max(1);
    let tail_batch = rpc
        .call_typed(&ListpaysRequest {
            bolt11: None,
            payment_hash: None,
            status: Some(ListpaysStatus::COMPLETE),
            index: Some(ListpaysIndex::UPDATED),
            start: Some(tail_start),
            limit: Some(u32::try_from(PAGE_SIZE)?),
        })
        .await?
        .pays;

    let mut tail_reached_cutoff = false;
    let mut tail_rows: VecDeque<Pays> = VecDeque::new();
    for pay in tail_batch {
        let Some(_updated_index) = pay.updated_index else {
            continue;
        };
        let Some(completed_at) = pay.completed_at else {
            continue;
        };
        if completed_at < cutoff_timestamp {
            tail_reached_cutoff = true;
            continue;
        }
        process_pay(
            pay,
            completed_at,
            config,
            description_wanted,
            preimage_wanted,
            &mut alias_cache,
            full_node_data,
            rpc,
            &plugin,
            Some((&mut tail_rows, config.pays_limit)),
        )
        .await?;
    }

    let mut prefix_rows: VecDeque<Pays> = VecDeque::new();
    if tail_start > 1 && !tail_reached_cutoff {
        if let Some(start_idx) =
            find_pay_cutoff_index(rpc, tail_start, cutoff_timestamp, &mut rpc_calls).await?
        {
            let prefix_limit = if config.pays_limit > 0 {
                Some(config.pays_limit.saturating_sub(tail_rows.len()))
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
                    .call_typed(&ListpaysRequest {
                        bolt11: None,
                        payment_hash: None,
                        status: Some(ListpaysStatus::COMPLETE),
                        index: Some(ListpaysIndex::UPDATED),
                        start: Some(cursor),
                        limit: Some(page_limit),
                    })
                    .await?
                    .pays;
                if batch.is_empty() {
                    break;
                }
                let batch_len = batch.len();
                let mut last_idx = cursor;
                let mut hit_tail = false;
                let cap = prefix_limit.unwrap_or(0);
                for pay in batch {
                    let Some(idx) = pay.updated_index else {
                        continue;
                    };
                    last_idx = idx;
                    if idx >= tail_start {
                        hit_tail = true;
                        break;
                    }
                    let Some(completed_at) = pay.completed_at else {
                        continue;
                    };
                    if completed_at < cutoff_timestamp {
                        continue;
                    }
                    process_pay(
                        pay,
                        completed_at,
                        config,
                        description_wanted,
                        preimage_wanted,
                        &mut alias_cache,
                        full_node_data,
                        rpc,
                        &plugin,
                        if totals_only {
                            None
                        } else {
                            Some((&mut prefix_rows, cap))
                        },
                    )
                    .await?;
                }
                if hit_tail || batch_len < page_len_usize {
                    break;
                }
                cursor = last_idx + 1;
            }
        }
    }

    log::debug!(
        "Build pays table in {rpc_calls} calls. Total: {}ms",
        now.elapsed().as_millis()
    );

    let mut combined = Vec::with_capacity(prefix_rows.len() + tail_rows.len());
    combined.extend(prefix_rows);
    combined.extend(tail_rows);
    combined.sort_by_key(|x| x.completed_at);
    full_node_data.pays = combined;

    if description_wanted {
        extract_pay_descriptions(now, rpc, full_node_data).await?;
    }

    Ok(())
}

async fn find_pay_cutoff_index(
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
            .call_typed(&ListpaysRequest {
                bolt11: None,
                payment_hash: None,
                status: Some(ListpaysStatus::COMPLETE),
                index: Some(ListpaysIndex::UPDATED),
                start: Some(probe),
                limit: Some(1),
            })
            .await?
            .pays
            .into_iter()
            .next();

        match first.and_then(|p| p.updated_index.map(|idx| (idx, p.completed_at))) {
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
            .call_typed(&ListpaysRequest {
                bolt11: None,
                payment_hash: None,
                status: Some(ListpaysStatus::COMPLETE),
                index: Some(ListpaysIndex::UPDATED),
                start: Some(mid),
                limit: Some(1),
            })
            .await?
            .pays
            .into_iter()
            .next();

        match first.and_then(|p| p.updated_index.map(|idx| (idx, p.completed_at))) {
            None => hi_in = mid,
            Some((idx, _)) if idx >= hi_in => hi_in = mid,
            Some((idx, Some(ts))) if ts < cutoff_timestamp => lo_old = idx,
            Some((idx, _)) => hi_in = idx,
        }
    }

    Ok(Some(lo_old + 1))
}

#[allow(clippy::too_many_arguments)]
async fn process_pay(
    pay: ListpaysPays,
    completed_at: u64,
    config: &Config,
    description_wanted: bool,
    preimage_wanted: bool,
    alias_cache: &mut HashMap<PublicKey, String>,
    full_node_data: &mut FullNodeData,
    rpc: &mut ClnRpc,
    plugin: &Plugin<PluginState>,
    rows_target: Option<(&mut VecDeque<Pays>, usize)>,
) -> Result<(), Error> {
    let msats_sent = if let Some(amt_sent) = pay.amount_sent_msat {
        amt_sent.msat()
    } else {
        log::warn!(
            "Completed pay with payment_hash {} has no amount_sent_msat",
            pay.payment_hash
        );
        return Ok(());
    };

    let is_self_pay = pay.destination == Some(full_node_data.my_pubkey);
    let msats_requested = pay.amount_msat.map(|a| Amount::msat(&a));
    let fee_msat = msats_requested
        .map(|amt| {
            msats_sent.checked_sub(amt).ok_or_else(|| {
                anyhow!(
                    "Completed pay {} has amount_sent_msat ({msats_sent}) smaller than amount_msat ({amt})",
                    pay.payment_hash
                )
            })
        })
        .transpose()?;

    accumulate_totals(
        is_self_pay,
        fee_msat,
        full_node_data,
        msats_requested,
        msats_sent,
    );

    if is_self_pay {
        full_node_data.totals.pays.self_count += 1;
        return Ok(());
    }

    full_node_data.totals.pays.count += 1;

    let Some((rows, row_cap)) = rows_target else {
        return Ok(());
    };

    let destination = if let Some(dest) = pay.destination {
        if let Some(cached) = alias_cache.get(&dest) {
            Some(cached.clone())
        } else {
            let alias = get_alias(rpc, plugin, dest).await?;
            let resolved = format_pay_alias(&alias, dest, config.utf8);
            alias_cache.insert(dest, resolved.clone());
            Some(resolved)
        }
    } else {
        None
    };

    let (description_status, description) = if description_wanted {
        get_pay_description_and_status(pay.description, pay.bolt11, pay.bolt12, row_cap == 0)
    } else {
        (DescriptionStatus::Processed, None)
    };

    let preimage = if preimage_wanted {
        pay.preimage
            .map(|p| hex_encode(&p.to_vec()))
            .unwrap_or_default()
    } else {
        String::new()
    };

    let item = Pays {
        completed_at,
        payment_hash: pay.payment_hash.to_string(),
        msats_sent,
        sats_sent: rounded_div_u64(msats_sent, 1_000),
        destination,
        description,
        preimage,
        msats_requested,
        sats_requested: msats_requested.map(|a| rounded_div_u64(a, 1_000)),
        fee_msats: fee_msat,
        fee_sats: fee_msat.map(|f| rounded_div_u64(f, 1_000)),
        description_status,
    };

    if row_cap > 0 && rows.len() == row_cap {
        rows.pop_front();
    }
    rows.push_back(item);
    Ok(())
}

fn get_pay_description_and_status(
    description: Option<String>,
    bolt11: Option<String>,
    bolt12: Option<String>,
    decode_bolt11_inline: bool,
) -> (DescriptionStatus, Option<String>) {
    if let Some(desc) = description {
        (DescriptionStatus::Processed, Some(desc))
    } else if let Some(b11) = bolt11 {
        if decode_bolt11_inline {
            let desc = match Bolt11Invoice::from_str(&b11) {
                Ok(decoded) => Some(decoded.description().to_string()),
                Err(_) => {
                    log::warn!("Could not decode bolt11, skipping");
                    None
                }
            };
            (DescriptionStatus::Processed, desc)
        } else {
            (DescriptionStatus::Bolt11, Some(b11))
        }
    } else if let Some(b12) = bolt12 {
        (DescriptionStatus::Bolt12, Some(b12))
    } else {
        (DescriptionStatus::Processed, None)
    }
}

fn accumulate_totals(
    is_self_pay: bool,
    fee_msat: Option<u64>,
    full_node_data: &mut FullNodeData,
    amount_msat: Option<u64>,
    amount_sent_msat: u64,
) {
    if is_self_pay {
        if let Some(fee) = fee_msat {
            accumulate_msat(&mut full_node_data.totals.pays.self_fees_msat, fee);
        }
        if let Some(amt) = amount_msat {
            accumulate_msat(&mut full_node_data.totals.pays.self_amount_msat, amt);
        }
        accumulate_msat(
            &mut full_node_data.totals.pays.self_amount_sent_msat,
            amount_sent_msat,
        );
    } else {
        if let Some(fee) = fee_msat {
            accumulate_msat(&mut full_node_data.totals.pays.fees_msat, fee);
        }
        if let Some(amt) = amount_msat {
            accumulate_msat(&mut full_node_data.totals.pays.amount_msat, amt);
        }
        accumulate_msat(
            &mut full_node_data.totals.pays.amount_sent_msat,
            amount_sent_msat,
        );
    }
}

async fn extract_pay_descriptions(
    now: Instant,
    rpc: &mut ClnRpc,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    for pay in &mut full_node_data.pays {
        match pay.description_status {
            DescriptionStatus::Processed => {}
            DescriptionStatus::Bolt11 => {
                let Ok(decoded_invoice) = Bolt11Invoice::from_str(
                    pay.description
                        .as_ref()
                        .ok_or_else(|| anyhow!("expected bolt11 string to decode"))?,
                ) else {
                    pay.description = None;
                    log::warn!("Could not decode bolt11, skipping");
                    continue;
                };
                pay.description = Some(decoded_invoice.description().to_string());
            }
            DescriptionStatus::Bolt12 => {
                pay.description = rpc
                    .call_typed(&DecodeRequest {
                        string: pay
                            .description
                            .as_ref()
                            .ok_or_else(|| anyhow!("expected bolt12 string to decode"))?
                            .to_owned(),
                    })
                    .await?
                    .offer_description;
            }
        }
    }

    log::debug!(
        "Extracted pays descriptions done. Total: {}ms",
        now.elapsed().as_millis()
    );
    Ok(())
}

#[allow(clippy::too_many_lines)]
pub fn format_pays(
    config: &Config,
    full_node_data: &mut FullNodeData,
    fmts: &mut LocaleFormatters,
    out: &mut String,
) -> Result<(), Error> {
    let pays = std::mem::take(&mut full_node_data.pays);
    let count = pays.len();
    let cols = &config.pays_columns;

    let mut rows = Vec::with_capacity(count + 1);
    rows.push(cols.iter().map(|c| Text::new(c.to_string())).collect());

    let mut needs_dest_width = false;
    let mut needs_desc_width = false;

    for mut pay in pays {
        let mut row = Vec::with_capacity(cols.len());
        for col in cols {
            let cell = match col {
                PaysColumns::completed_at => fmts.format_timestamp_or_error(pay.completed_at),
                PaysColumns::payment_hash => std::mem::take(&mut pay.payment_hash),
                PaysColumns::msats_requested => pay
                    .msats_requested
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
                PaysColumns::sats_requested => pay
                    .sats_requested
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
                PaysColumns::msats_sent => fmts.u64_to_sat_string(pay.msats_sent),
                PaysColumns::sats_sent => fmts.u64_to_sat_string(pay.sats_sent),
                PaysColumns::fee_msats => pay
                    .fee_msats
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
                PaysColumns::fee_sats => pay
                    .fee_sats
                    .map_or_else(|| MISSING_VALUE.to_owned(), |v| fmts.u64_to_sat_string(v)),
                PaysColumns::destination => apply_cell_width_fast(
                    pay.destination
                        .take()
                        .unwrap_or_else(|| MISSING_VALUE.to_owned()),
                    config.max_alias_length,
                    &mut needs_dest_width,
                ),
                PaysColumns::description => {
                    let escaped = replace_escaping_chars_owned(
                        pay.description
                            .take()
                            .unwrap_or_else(|| MISSING_VALUE.to_owned()),
                    );
                    apply_cell_width_fast(escaped, config.max_desc_length, &mut needs_desc_width)
                }
                PaysColumns::preimage => std::mem::take(&mut pay.preimage),
            };
            row.push(Text::new(cell));
        }
        rows.push(row);
    }

    let mut paystable = Builder::from_vec(rows).build();
    config.flow_style.apply(&mut paystable);

    for (idx, col) in cols.iter().enumerate() {
        if PaysColumns::NUMERICAL.contains(col) || PaysColumns::OPTIONAL_NUMERICAL.contains(col) {
            paystable.with(Modify::new(Columns::one(idx)).with(Alignment::right()));
        }
        match col {
            PaysColumns::destination => {
                apply_column_width(
                    &mut paystable,
                    idx,
                    config.max_alias_length,
                    needs_dest_width,
                )?;
            }
            PaysColumns::description => {
                apply_column_width(
                    &mut paystable,
                    idx,
                    config.max_desc_length,
                    needs_desc_width,
                )?;
            }
            _ => {}
        }
    }

    paystable.with(Modify::new(Rows::first()).with(Alignment::center()));

    let mut pays_totals = String::new();

    if let Some(pays_amount_sent_msat) = full_node_data.totals.pays.amount_sent_msat {
        write!(
            pays_totals,
            "\nTotal of {} pays in the last {}h: {} sats_requested {} sats_sent {} fee_sats",
            full_node_data.totals.pays.count,
            config.pays,
            if let Some(amt) = full_node_data.totals.pays.amount_msat {
                fmts.u64_to_sat_string(rounded_div_u64(amt, 1_000))
            } else {
                MISSING_VALUE.to_owned()
            },
            fmts.u64_to_sat_string(rounded_div_u64(pays_amount_sent_msat, 1_000)),
            if let Some(fee) = full_node_data.totals.pays.fees_msat {
                fmts.u64_to_sat_string(rounded_div_u64(fee, 1000))
            } else {
                MISSING_VALUE.to_owned()
            },
        )?;
    }

    if let Some(pays_self_amount_sent_msat) = full_node_data.totals.pays.self_amount_sent_msat {
        write!(
            pays_totals,
            "\nTotal of {} self-pays in the last {}h: {} sats_requested {} sats_sent {} fee_sats",
            full_node_data.totals.pays.self_count,
            config.pays,
            if let Some(amt) = full_node_data.totals.pays.self_amount_msat {
                fmts.u64_to_sat_string(rounded_div_u64(amt, 1_000))
            } else {
                MISSING_VALUE.to_owned()
            },
            fmts.u64_to_sat_string(rounded_div_u64(pays_self_amount_sent_msat, 1_000)),
            if let Some(fee) = full_node_data.totals.pays.self_fees_msat {
                fmts.u64_to_sat_string(rounded_div_u64(fee, 1000))
            } else {
                MISSING_VALUE.to_owned()
            },
        )?;
    }

    if !pays_totals.is_empty() {
        paystable.with(Panel::footer(pays_totals));
    }

    write!(
        out,
        "\n\npays (last {}h, limit: {}):\n",
        config.pays,
        if config.pays_limit > 0 {
            format!("{}/{}", count, config.pays_limit)
        } else {
            "off".to_owned()
        }
    )?;
    writeln!(out, "{paystable}")?;

    Ok(())
}
