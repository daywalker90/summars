#[cfg(feature = "hold")]
use std::collections::BTreeMap;
use std::fmt::Write;
#[cfg(feature = "hold")]
use std::str::FromStr;

use anyhow::{Error, anyhow};
use cln_plugin::Plugin;
use cln_rpc::{
    ClnRpc,
    model::{
        requests::{
            ListinvoicesIndex,
            ListinvoicesRequest,
            WaitIndexname,
            WaitRequest,
            WaitSubsystem,
        },
        responses::{ListinvoicesInvoices, ListinvoicesInvoicesStatus},
    },
    primitives::Amount,
};
use jiff::Timestamp;
#[cfg(feature = "hold")]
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

#[cfg(feature = "hold")]
use crate::hold::{
    InvoiceState,
    ListRequest,
    list_request::{Constraint, Pagination},
};
#[cfg(feature = "hold")]
use crate::structs::{InvoicesFilterStats, InvoicesTotals};
use crate::{
    structs::{
        Config,
        FETCH_PAGE_SIZE,
        FullNodeData,
        Invoices,
        InvoicesColumns,
        MISSING_VALUE,
        Opt,
        PAGE_SIZE,
        PluginState,
        TableColumn,
    },
    util::{
        LocaleFormatters,
        accumulate_msat,
        apply_cell_width_fast,
        apply_column_width,
        cutoff_timestamp_from_hours,
        hex_encode,
        malformed_entries_footer,
        replace_escaping_chars_owned,
        rounded_div_u64,
    },
};

struct InvoicesAccumulator {
    oldest_updated: u64,
    cutoff_timestamp: u64,
    invoices_rows: Vec<Invoices>,
}

#[cfg(feature = "hold")]
#[derive(Default)]
struct HoldInvoicesResult {
    invoices: BTreeMap<i64, Invoices>,
    totals: InvoicesTotals,
    filter_stats: InvoicesFilterStats,
    malformed_count: u64,
}

pub async fn gather_invoices_data(
    #[cfg_attr(not(feature = "hold"), allow(unused_variables))] plugin: Plugin<PluginState>,
    rpc: &mut ClnRpc,
    config: &Config,
    now: Instant,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    let now_utc = u64::try_from(Timestamp::now().as_second())
        .map_err(|_| anyhow!("System clock is before Unix epoch"))?;
    let cutoff_timestamp =
        cutoff_timestamp_from_hours(now_utc, config.invoices, Opt::Invoices.as_key())?;

    let mut invoices_acc = InvoicesAccumulator {
        oldest_updated: now_utc,
        cutoff_timestamp,
        invoices_rows: Vec::new(),
    };

    #[cfg(feature = "hold")]
    let has_hold = plugin.state().hold_client.lock().is_some();

    #[cfg(feature = "hold")]
    if has_hold {
        let ((), hold_res) = tokio::try_join!(
            process_invoice_batches(now, &mut invoices_acc, config, rpc, full_node_data),
            process_hold_invoices(&plugin, now, cutoff_timestamp, config),
        )?;
        full_node_data.totals.invoices.count = full_node_data
            .totals
            .invoices
            .count
            .checked_add(hold_res.totals.count)
            .ok_or_else(|| anyhow!("Invoice total count overflow"))?;
        if let Some(amt) = hold_res.totals.amount_received_msat {
            accumulate_msat(
                &mut full_node_data.totals.invoices.amount_received_msat,
                amt,
            )?;
        }
        full_node_data.invoices_filter_stats.filter_count = full_node_data
            .invoices_filter_stats
            .filter_count
            .checked_add(hold_res.filter_stats.filter_count)
            .ok_or_else(|| anyhow!("Filtered invoice count overflow"))?;
        full_node_data.invoices_filter_stats.filter_amt_sum_msat = full_node_data
            .invoices_filter_stats
            .filter_amt_sum_msat
            .checked_add(hold_res.filter_stats.filter_amt_sum_msat)
            .ok_or_else(|| anyhow!("Filtered invoice amount sum overflow"))?;
        full_node_data.malformed_counts.invoices = full_node_data
            .malformed_counts
            .invoices
            .checked_add(hold_res.malformed_count)
            .ok_or_else(|| anyhow!("Malformed invoice count overflow"))?;
        invoices_acc
            .invoices_rows
            .extend(hold_res.invoices.into_values());
    } else {
        process_invoice_batches(now, &mut invoices_acc, config, rpc, full_node_data).await?;
    }

    #[cfg(not(feature = "hold"))]
    process_invoice_batches(now, &mut invoices_acc, config, rpc, full_node_data).await?;

    full_node_data.invoices = invoices_acc.invoices_rows;
    log::debug!("Chained invoices. Total {}ms", now.elapsed().as_millis());

    limit_and_sort_invoices_data(config, full_node_data);

    #[cfg(feature = "hold")]
    if has_hold {
        decode_holdinvoice_descriptions(now, full_node_data, config);
    }

    Ok(())
}

async fn process_invoice_batches(
    now: Instant,
    invoices_acc: &mut InvoicesAccumulator,
    config: &Config,
    rpc: &mut ClnRpc,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    let max_index = rpc
        .call_typed(&WaitRequest {
            indexname: WaitIndexname::UPDATED,
            subsystem: WaitSubsystem::INVOICES,
            nextvalue: 0,
        })
        .await?
        .updated
        .unwrap_or(0);
    if max_index == 0 {
        log::debug!("Current invoices index: 0, no invoices found");
        return Ok(());
    }

    let Some(first_index) = rpc
        .call_typed(&ListinvoicesRequest {
            label: None,
            invstring: None,
            payment_hash: None,
            offer_id: None,
            index: Some(ListinvoicesIndex::UPDATED),
            start: Some(1),
            limit: Some(1),
        })
        .await?
        .invoices
        .first()
        .and_then(|i| i.updated_index)
    else {
        log::debug!("Current invoices index: {max_index}, no invoices found");
        return Ok(());
    };
    log::debug!("Current invoices index: {max_index}, first index: {first_index}");

    let preimage_wanted =
        config.invoices_columns.contains(&InvoicesColumns::preimage) || config.json;
    let hash_wanted = config
        .invoices_columns
        .contains(&InvoicesColumns::payment_hash)
        || config.json;
    let desc_wanted = config
        .invoices_columns
        .contains(&InvoicesColumns::description)
        || config.json;

    let mut loop_count = 0;
    let mut upper_bound = max_index.saturating_add(1);
    // Start with a 1000-row tail chunk so typical recent windows finish quickly
    // (and satisfy `invoices_limit` early) before stepping up to 5000-row pages.
    let mut current_index = max_index.saturating_sub(PAGE_SIZE - 1).max(first_index);
    let mut empty_step = FETCH_PAGE_SIZE;

    while invoices_acc.oldest_updated >= invoices_acc.cutoff_timestamp {
        let totals_only =
            config.invoices_limit > 0 && invoices_acc.invoices_rows.len() >= config.invoices_limit;

        let mut cursor = current_index;
        let mut saw_in_range = false;
        while cursor < upper_bound {
            loop_count += 1;
            let span = upper_bound - cursor;
            let limit = u32::try_from(span.min(FETCH_PAGE_SIZE))?;
            let limit_usize = usize::try_from(limit)?;

            let invoices = rpc
                .call_typed(&ListinvoicesRequest {
                    label: None,
                    invstring: None,
                    payment_hash: None,
                    offer_id: None,
                    index: Some(ListinvoicesIndex::UPDATED),
                    start: Some(cursor),
                    limit: Some(limit),
                })
                .await?
                .invoices;

            let (batch_len, last_idx, any_in_range) = build_invoices_table(
                invoices_acc,
                invoices,
                upper_bound,
                totals_only,
                preimage_wanted,
                hash_wanted,
                desc_wanted,
                full_node_data,
                config,
            )?;

            if any_in_range {
                saw_in_range = true;
            }
            if !any_in_range || batch_len < limit_usize || last_idx + 1 >= upper_bound {
                break;
            }
            cursor = last_idx + 1;
        }

        if current_index <= first_index {
            break;
        }
        upper_bound = current_index;
        if saw_in_range {
            empty_step = FETCH_PAGE_SIZE;
            current_index = current_index
                .saturating_sub(FETCH_PAGE_SIZE)
                .max(first_index);
        } else {
            // Empty gap (e.g. deleted expired invoices): jump backwards exponentially.
            empty_step = empty_step.saturating_mul(2);
            current_index = current_index.saturating_sub(empty_step).max(first_index);
        }
    }

    log::debug!(
        "Build invoices table in {loop_count} calls. Total: {}ms",
        now.elapsed().as_millis()
    );

    Ok(())
}

fn limit_and_sort_invoices_data(config: &Config, full_node_data: &mut FullNodeData) {
    full_node_data.invoices.sort_by_key(|x| x.paid_at);

    if config.invoices_limit > 0 && full_node_data.invoices.len() > config.invoices_limit {
        full_node_data
            .invoices
            .drain(0..full_node_data.invoices.len() - config.invoices_limit);
    }
}

#[cfg(feature = "hold")]
async fn process_hold_invoices(
    plugin: &Plugin<PluginState>,
    now: Instant,
    cutoff_timestamp: u64,
    config: &Config,
) -> Result<HoldInvoicesResult, Error> {
    let Some(mut hold_client) = plugin.state().hold_client.lock().clone() else {
        return Err(anyhow!("hold client vanished"));
    };

    #[allow(clippy::clone_on_copy)]
    let mut index_helper = plugin.state().hold_pagination_helper.lock().clone();

    if config.invoices > index_helper.last_window {
        index_helper.first_index = 1;
    }
    index_helper.last_window = config.invoices;

    log::debug!("first_index: {}", index_helper.first_index);

    let description_wanted = config
        .invoices_columns
        .contains(&InvoicesColumns::description)
        || config.json;

    let mut current_index = index_helper.first_index;
    let mut new_first_index = i64::MAX;
    let mut loop_count = 0;
    let mut res = HoldInvoicesResult::default();

    loop {
        loop_count += 1;
        let holdinvoices = hold_client
            .list(ListRequest {
                constraint: Some(Constraint::Pagination(Pagination {
                    index_start: current_index,
                    limit: PAGE_SIZE,
                })),
            })
            .await?
            .into_inner()
            .invoices;

        if holdinvoices.is_empty() {
            break;
        }
        let last_len = holdinvoices.len();
        current_index = holdinvoices.last().unwrap().id + 1;

        process_hold_invoice_batch(
            holdinvoices,
            cutoff_timestamp,
            description_wanted,
            config,
            &mut new_first_index,
            &mut res,
        )?;

        if last_len < usize::try_from(PAGE_SIZE)? {
            break;
        }
    }

    log::debug!("last_index: {}", current_index - 1);
    if new_first_index < i64::MAX {
        index_helper.first_index = new_first_index;
    } else {
        index_helper.first_index = current_index;
    }
    log::debug!("new_first_index: {}", index_helper.first_index);
    log::debug!(
        "Build holdinvoices table in {} calls. Total: {}ms",
        loop_count,
        now.elapsed().as_millis()
    );

    *plugin.state().hold_pagination_helper.lock() = index_helper;
    Ok(res)
}

#[cfg(feature = "hold")]
fn process_hold_invoice_batch(
    holdinvoices: Vec<crate::hold::Invoice>,
    cutoff_timestamp: u64,
    description_wanted: bool,
    config: &Config,
    new_first_index: &mut i64,
    res: &mut HoldInvoicesResult,
) -> Result<(), Error> {
    for invoice in holdinvoices {
        if invoice.state() == InvoiceState::Cancelled {
            continue;
        }
        if invoice.state() != InvoiceState::Paid {
            if invoice.id < *new_first_index {
                *new_first_index = invoice.id;
            }
            continue;
        }

        let Some(inv_paid_at) = invoice.settled_at else {
            log::warn!(
                "Skipping malformed paid hold invoice {}: missing settled_at",
                invoice.id
            );
            res.malformed_count += 1;
            continue;
        };

        if inv_paid_at >= cutoff_timestamp {
            if invoice.id < *new_first_index {
                *new_first_index = invoice.id;
            }

            let msats_received = match sum_paid_hold_htlcs_msat(invoice.id, &invoice.htlcs) {
                Ok(msats) => msats,
                Err(e) => {
                    log::warn!("Skipping malformed hold invoice {}: {e}", invoice.id);
                    res.malformed_count += 1;
                    continue;
                }
            };
            accumulate_msat(&mut res.totals.amount_received_msat, msats_received)?;
            res.totals.count = res
                .totals
                .count
                .checked_add(1)
                .ok_or_else(|| anyhow!("Hold invoice total count overflow"))?;

            if let Some(if_amt) = config.invoices_filter_amt_msat {
                if msats_received <= if_amt {
                    res.filter_stats.filter_amt_sum_msat = res
                        .filter_stats
                        .filter_amt_sum_msat
                        .checked_add(msats_received)
                        .ok_or_else(|| anyhow!("Filtered hold invoice amount sum overflow"))?;
                    res.filter_stats.filter_count = res
                        .filter_stats
                        .filter_count
                        .checked_add(1)
                        .ok_or_else(|| anyhow!("Filtered hold invoice count overflow"))?;

                    continue;
                }
            }

            // Save the bolt11 in the description field and only decode the description after
            // limit is applied
            let description = if description_wanted {
                Some(invoice.invoice)
            } else {
                None
            };

            res.invoices.insert(
                invoice.id,
                Invoices {
                    paid_at: inv_paid_at,
                    label: "holdinvoice".to_owned(),
                    msats_received,
                    sats_received: rounded_div_u64(msats_received, 1_000),
                    description,
                    payment_hash: hex_encode(&invoice.payment_hash),
                    preimage: invoice
                        .preimage
                        .as_deref()
                        .map(hex_encode)
                        .unwrap_or_default(),
                    is_hold: true,
                },
            );
        }
    }
    Ok(())
}

#[cfg(feature = "hold")]
fn sum_paid_hold_htlcs_msat(invoice_id: i64, htlcs: &[crate::hold::Htlc]) -> Result<u64, Error> {
    htlcs
        .iter()
        .filter(|h| h.state() == InvoiceState::Paid)
        .try_fold(0_u64, |acc, h| {
            acc.checked_add(h.msat).ok_or_else(|| {
                anyhow!(
                    "Hold invoice {invoice_id} paid HTLC amount overflow: {acc} + {}",
                    h.msat
                )
            })
        })
}

#[cfg(all(test, feature = "hold"))]
mod hold_tests {
    use super::*;

    fn dummy_htlc(state: InvoiceState, msat: u64) -> crate::hold::Htlc {
        crate::hold::Htlc {
            id: 1,
            state: state as i32,
            scid: String::new(),
            channel_id: 0,
            msat,
            created_at: 0,
            cltv_expiry: None,
        }
    }

    #[test]
    fn test_sum_paid_hold_htlcs_msat() {
        let htlcs = vec![
            dummy_htlc(InvoiceState::Paid, 1_000),
            dummy_htlc(InvoiceState::Cancelled, 5_000),
            dummy_htlc(InvoiceState::Accepted, 2_000),
            dummy_htlc(InvoiceState::Paid, 2_500),
        ];
        assert_eq!(sum_paid_hold_htlcs_msat(1, &htlcs).unwrap(), 3_500);

        let overflowing = vec![
            dummy_htlc(InvoiceState::Paid, u64::MAX),
            dummy_htlc(InvoiceState::Paid, 1),
        ];
        assert!(sum_paid_hold_htlcs_msat(2, &overflowing).is_err());
    }

    fn dummy_hold_invoice(
        id: i64,
        state: InvoiceState,
        settled_at: Option<u64>,
        htlcs: Vec<crate::hold::Htlc>,
    ) -> crate::hold::Invoice {
        crate::hold::Invoice {
            id,
            payment_hash: vec![0xaa; 32],
            preimage: Some(vec![0xbb; 32]),
            invoice: String::new(),
            state: state as i32,
            created_at: 1_000,
            settled_at,
            htlcs,
            min_cltv_expiry: None,
        }
    }

    #[test]
    fn test_process_hold_invoice_batch_skips_malformed() {
        let config = Config::new();
        let batch = vec![
            // Cancelled and unpaid hold invoices are ignored without counting as malformed.
            dummy_hold_invoice(1, InvoiceState::Cancelled, None, vec![]),
            dummy_hold_invoice(2, InvoiceState::Unpaid, None, vec![]),
            // Paid hold invoice missing settled_at is malformed and skipped.
            dummy_hold_invoice(
                3,
                InvoiceState::Paid,
                None,
                vec![dummy_htlc(InvoiceState::Paid, 1_000)],
            ),
            // Paid hold invoice with overflowing HTLC sum is malformed and must not poison batch.
            dummy_hold_invoice(
                4,
                InvoiceState::Paid,
                Some(2_000),
                vec![
                    dummy_htlc(InvoiceState::Paid, u64::MAX),
                    dummy_htlc(InvoiceState::Paid, 1),
                ],
            ),
            // Valid paid hold invoice after malformed entries is still processed.
            dummy_hold_invoice(
                5,
                InvoiceState::Paid,
                Some(2_100),
                vec![dummy_htlc(InvoiceState::Paid, 5_000)],
            ),
        ];
        let mut new_first_index = i64::MAX;
        let mut res = HoldInvoicesResult::default();
        process_hold_invoice_batch(batch, 1_500, false, &config, &mut new_first_index, &mut res)
            .unwrap();

        assert_eq!(res.malformed_count, 2);
        assert_eq!(res.totals.count, 1);
        assert_eq!(res.totals.amount_received_msat, Some(5_000));
        assert_eq!(res.invoices.len(), 1);
        assert!(res.invoices.contains_key(&5));
        assert_eq!(new_first_index, 2);
    }
}

#[cfg(feature = "hold")]
fn decode_holdinvoice_descriptions(
    now: Instant,
    full_node_data: &mut FullNodeData,
    config: &Config,
) {
    let description_wanted = config
        .invoices_columns
        .contains(&InvoicesColumns::description)
        || config.json;

    if !description_wanted {
        return;
    }

    for invoice in &mut full_node_data.invoices {
        if invoice.is_hold {
            if let Some(description) = &invoice.description {
                let decoded_invoice = match Bolt11Invoice::from_str(description) {
                    Ok(o) => o,
                    Err(e) => {
                        log::warn!("Could not decode holdinvoice bolt11 `{description}`: {e}");
                        invoice.description = None;
                        continue;
                    }
                };
                invoice.description = Some(decoded_invoice.description().to_string());
            }
        }
    }
    log::debug!(
        "Decoded descriptions for holdinvoices. Total {}ms",
        now.elapsed().as_millis()
    );
}
#[allow(clippy::too_many_arguments)]
fn build_invoices_table(
    invoices_acc: &mut InvoicesAccumulator,
    invoices: Vec<ListinvoicesInvoices>,
    upper_bound: u64,
    totals_only: bool,
    preimage_wanted: bool,
    hash_wanted: bool,
    desc_wanted: bool,
    full_node_data: &mut FullNodeData,
    config: &Config,
) -> Result<(usize, u64, bool), Error> {
    let batch_len = invoices.len();
    let mut last_idx = 0;
    let mut any_in_range = false;
    for invoice in invoices {
        let Some(updated_index) = invoice.updated_index else {
            continue;
        };
        if updated_index >= upper_bound {
            continue;
        }
        any_in_range = true;
        if updated_index > last_idx {
            last_idx = updated_index;
        }
        if ListinvoicesInvoicesStatus::PAID != invoice.status {
            continue;
        }
        let Some(inv_paid_at) = invoice.paid_at else {
            log::warn!(
                "Skipping malformed paid invoice `{}`: missing paid_at",
                invoice.label
            );
            full_node_data.malformed_counts.invoices += 1;
            continue;
        };
        if inv_paid_at <= invoices_acc.oldest_updated {
            invoices_acc.oldest_updated = inv_paid_at;
        }
        if inv_paid_at >= invoices_acc.cutoff_timestamp {
            let Some(amount_received_msat) = invoice.amount_received_msat else {
                log::warn!(
                    "Skipping malformed paid invoice `{}`: missing amount_received_msat",
                    invoice.label
                );
                full_node_data.malformed_counts.invoices += 1;
                continue;
            };
            let msats_received = Amount::msat(&amount_received_msat);

            accumulate_msat(
                &mut full_node_data.totals.invoices.amount_received_msat,
                msats_received,
            )?;
            full_node_data.totals.invoices.count = full_node_data
                .totals
                .invoices
                .count
                .checked_add(1)
                .ok_or_else(|| anyhow!("Invoice total count overflow"))?;

            if let Some(if_amt) = config.invoices_filter_amt_msat {
                if msats_received <= if_amt {
                    full_node_data.invoices_filter_stats.filter_amt_sum_msat = full_node_data
                        .invoices_filter_stats
                        .filter_amt_sum_msat
                        .checked_add(msats_received)
                        .ok_or_else(|| anyhow!("Filtered invoice amount sum overflow"))?;
                    full_node_data.invoices_filter_stats.filter_count = full_node_data
                        .invoices_filter_stats
                        .filter_count
                        .checked_add(1)
                        .ok_or_else(|| anyhow!("Filtered invoice count overflow"))?;
                    continue;
                }
            }

            if totals_only {
                continue;
            }

            let payment_hash = if hash_wanted {
                invoice.payment_hash.to_string()
            } else {
                String::new()
            };
            let preimage = if preimage_wanted {
                invoice
                    .payment_preimage
                    .map(|p| hex_encode(&p.to_vec()))
                    .unwrap_or_default()
            } else {
                String::new()
            };

            invoices_acc.invoices_rows.push(Invoices {
                paid_at: inv_paid_at,
                label: invoice.label,
                msats_received,
                sats_received: rounded_div_u64(msats_received, 1_000),
                description: if desc_wanted {
                    invoice.description
                } else {
                    None
                },
                payment_hash,
                preimage,
                is_hold: false,
            });
        }
    }
    Ok((batch_len, last_idx, any_in_range))
}

#[allow(clippy::too_many_lines)]
pub fn format_invoices(
    config: &Config,
    full_node_data: &mut FullNodeData,
    fmts: &mut LocaleFormatters,
    out: &mut String,
) -> Result<(), Error> {
    let invoices = std::mem::take(&mut full_node_data.invoices);
    let count = invoices.len();
    let cols = &config.invoices_columns;

    let mut rows = Vec::with_capacity(count + 1);
    rows.push(cols.iter().map(|c| Text::new(c.to_string())).collect());

    let mut needs_label_width = false;
    let mut needs_desc_width = false;

    for mut inv in invoices {
        let mut row = Vec::with_capacity(cols.len());
        for col in cols {
            let cell = match col {
                InvoicesColumns::paid_at => fmts.format_timestamp_or_error(inv.paid_at),
                InvoicesColumns::label => apply_cell_width_fast(
                    std::mem::take(&mut inv.label),
                    config.max_label_length,
                    &mut needs_label_width,
                ),
                InvoicesColumns::description => {
                    let escaped = replace_escaping_chars_owned(
                        inv.description
                            .take()
                            .unwrap_or_else(|| MISSING_VALUE.to_owned()),
                    );
                    apply_cell_width_fast(escaped, config.max_desc_length, &mut needs_desc_width)
                }
                InvoicesColumns::msats_received => fmts.u64_to_sat_string(inv.msats_received),
                InvoicesColumns::sats_received => fmts.u64_to_sat_string(inv.sats_received),
                InvoicesColumns::payment_hash => std::mem::take(&mut inv.payment_hash),
                InvoicesColumns::preimage => std::mem::take(&mut inv.preimage),
            };
            row.push(Text::new(cell));
        }
        rows.push(row);
    }

    let mut invoicestable = Builder::from_vec(rows).build();
    config.flow_style.apply(&mut invoicestable);

    for (idx, col) in cols.iter().enumerate() {
        if InvoicesColumns::NUMERICAL.contains(col) {
            invoicestable.with(Modify::new(Columns::one(idx)).with(Alignment::right()));
        }
        match col {
            InvoicesColumns::label => {
                apply_column_width(
                    &mut invoicestable,
                    idx,
                    config.max_label_length,
                    needs_label_width,
                )?;
            }
            InvoicesColumns::description => {
                apply_column_width(
                    &mut invoicestable,
                    idx,
                    config.max_desc_length,
                    needs_desc_width,
                )?;
            }
            _ => {}
        }
    }

    invoicestable.with(Modify::new(Rows::first()).with(Alignment::center()));

    if full_node_data.invoices_filter_stats.filter_count > 0 {
        let filter_sum_result = format!(
            "\nFiltered {} invoice{} with {} sats total.",
            full_node_data.invoices_filter_stats.filter_count,
            if full_node_data.invoices_filter_stats.filter_count == 1 {
                ""
            } else {
                "s"
            },
            fmts.u64_to_sat_string(rounded_div_u64(
                full_node_data.invoices_filter_stats.filter_amt_sum_msat,
                1_000,
            )),
        );
        invoicestable.with(Panel::footer(filter_sum_result));
    }

    if let Some(inv_total) = full_node_data.totals.invoices.amount_received_msat {
        let invoices_total = format!(
            "\nTotal of {} invoices in the last {}h: {} sats_received",
            full_node_data.totals.invoices.count,
            config.invoices,
            fmts.u64_to_sat_string(rounded_div_u64(inv_total, 1000)),
        );
        invoicestable.with(Panel::footer(invoices_total));
    }

    if full_node_data.malformed_counts.invoices > 0 {
        invoicestable.with(Panel::footer(malformed_entries_footer(
            full_node_data.malformed_counts.invoices,
        )));
        invoicestable.with(Modify::new(Rows::last()).with(Alignment::left()));
    }

    write!(
        out,
        "\n\ninvoices (last {}h, limit: {}):\n",
        config.invoices,
        if config.invoices_limit > 0 {
            format!("{}/{}", count, config.invoices_limit)
        } else {
            "off".to_owned()
        }
    )?;
    writeln!(out, "{invoicestable}")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use cln_rpc::primitives::PublicKey;
    use serde_json::json;

    use super::*;

    #[test]
    fn test_build_invoices_table_skips_malformed_paid_invoices() {
        let config = Config::new();
        let pubkey = PublicKey::from_str(
            "020000000000000000000000000000000000000000000000000000000000000001",
        )
        .unwrap();
        let mut full_node_data = FullNodeData::new(pubkey, 0);
        let mut acc = InvoicesAccumulator {
            oldest_updated: 3_000,
            cutoff_timestamp: 1_500,
            invoices_rows: Vec::new(),
        };

        let invoices: Vec<ListinvoicesInvoices> = serde_json::from_value(json!([
            {
                "label": "unpaid-no-paid-at",
                "payment_hash": "0000000000000000000000000000000000000000000000000000000000000001",
                "status": "unpaid",
                "expires_at": 4_000,
                "created_index": 1,
                "updated_index": 1
            },
            {
                "label": "paid-no-paid-at",
                "payment_hash": "0000000000000000000000000000000000000000000000000000000000000002",
                "status": "paid",
                "expires_at": 4_000,
                "amount_received_msat": 1_000,
                "created_index": 2,
                "updated_index": 2
            },
            {
                "label": "paid-no-amount",
                "payment_hash": "0000000000000000000000000000000000000000000000000000000000000003",
                "status": "paid",
                "expires_at": 4_000,
                "paid_at": 2_000,
                "created_index": 3,
                "updated_index": 3
            },
            {
                "label": "paid-valid",
                "payment_hash": "0000000000000000000000000000000000000000000000000000000000000004",
                "status": "paid",
                "expires_at": 4_000,
                "paid_at": 2_100,
                "amount_received_msat": 5_000,
                "created_index": 4,
                "updated_index": 4
            }
        ]))
        .unwrap();

        let (batch_len, last_idx, any_in_range) = build_invoices_table(
            &mut acc,
            invoices,
            10,
            false,
            false,
            false,
            false,
            &mut full_node_data,
            &config,
        )
        .unwrap();

        assert_eq!(batch_len, 4);
        assert_eq!(last_idx, 4);
        assert!(any_in_range);
        assert_eq!(full_node_data.malformed_counts.invoices, 2);
        assert_eq!(full_node_data.totals.invoices.count, 1);
        assert_eq!(
            full_node_data.totals.invoices.amount_received_msat,
            Some(5_000)
        );
        assert_eq!(acc.invoices_rows.len(), 1);
        assert_eq!(acc.invoices_rows[0].label, "paid-valid");
    }
}
