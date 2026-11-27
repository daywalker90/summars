#[cfg(feature = "hold")]
use std::str::FromStr;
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
#[cfg(feature = "hold")]
use lightning_invoice::Bolt11Invoice;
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

#[cfg(feature = "hold")]
use crate::hold::{
    InvoiceState,
    ListRequest,
    list_request::{Constraint, Pagination},
};
use crate::{
    structs::{
        Config,
        FullNodeData,
        Invoices,
        InvoicesColumns,
        PAGE_SIZE,
        PluginState,
        TableColumn,
    },
    util::{
        accumulate_msat,
        hex_encode,
        replace_escaping_chars,
        rounded_div_u64,
        sort_columns,
        timestamp_to_localized_datetime_string,
        u64_to_sat_string,
    },
};

struct InvoicesAccumulator {
    oldest_updated: u64,
    cutoff_timestamp: u64,
    invoices_map: BTreeMap<u64, Invoices>,
    holdinvoices_map: BTreeMap<i64, Invoices>,
    filtered_set: HashSet<u64>,
}

pub async fn gather_invoices_data(
    #[cfg_attr(not(feature = "hold"), allow(unused_variables))] plugin: Plugin<PluginState>,
    rpc: &mut ClnRpc,
    config: &Config,
    now: Instant,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
    let now_utc = u64::try_from(Utc::now().timestamp())
        .map_err(|_| anyhow!("System clock is before Unix epoch"))?;
    let config_invoices_sec = config
        .invoices
        .checked_mul(60 * 60)
        .ok_or_else(|| anyhow!("summars-invoices overflow: `{}` hours", config.invoices))?;
    let cutoff_timestamp = now_utc.checked_sub(config_invoices_sec).ok_or_else(|| {
        anyhow!(
            "summars-invoices (`{}` hours) exceeds current Unix timestamp ({now_utc}s)",
            config.invoices
        )
    })?;

    let oldest_updated = now_utc;

    let invoices_map: BTreeMap<u64, Invoices> = BTreeMap::new();
    let holdinvoices_map: BTreeMap<i64, Invoices> = BTreeMap::new();

    let filtered_set: HashSet<u64> = HashSet::new();

    let mut invoices_acc = InvoicesAccumulator {
        oldest_updated,
        cutoff_timestamp,
        invoices_map,
        holdinvoices_map,
        filtered_set,
    };

    process_invoice_batches(now, &mut invoices_acc, config, rpc, full_node_data).await?;

    #[cfg(feature = "hold")]
    if plugin.state().hold_client.lock().is_some() {
        process_hold_invoices(&plugin, now, &mut invoices_acc, config, full_node_data).await?;
    }

    full_node_data.invoices = invoices_acc
        .invoices_map
        .into_values()
        .chain(invoices_acc.holdinvoices_map.into_values())
        .collect();
    log::debug!("Chained invoices. Total {}ms", now.elapsed().as_millis());

    limit_and_sort_invoices_data(config, full_node_data);

    #[cfg(feature = "hold")]
    if plugin.state().hold_client.lock().is_some() {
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
    let mut current_index = rpc
        .call_typed(&WaitRequest {
            indexname: WaitIndexname::UPDATED,
            subsystem: WaitSubsystem::INVOICES,
            nextvalue: 0,
        })
        .await?
        .updated
        .unwrap();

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
        log::debug!("Current invoices index: {current_index}, no invoices found");
        return Ok(());
    };
    log::debug!("Current invoices index: {current_index}, first index: {first_index}");

    let mut loop_count = 0;

    current_index = current_index.saturating_sub(PAGE_SIZE - 1);
    let mut limit = u32::try_from(PAGE_SIZE)?;

    while invoices_acc.oldest_updated >= invoices_acc.cutoff_timestamp {
        loop_count += 1;

        let invoices = rpc
            .call_typed(&ListinvoicesRequest {
                label: None,
                invstring: None,
                payment_hash: None,
                offer_id: None,
                index: Some(ListinvoicesIndex::UPDATED),
                start: Some(current_index),
                limit: Some(limit),
            })
            .await?
            .invoices;

        build_invoices_table(invoices_acc, invoices, full_node_data, config);

        if current_index <= 1 || current_index <= first_index {
            break;
        }
        limit = u32::min(u32::try_from(PAGE_SIZE)?, u32::try_from(current_index)?);
        current_index = current_index.saturating_sub(PAGE_SIZE);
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
    invoices_acc: &mut InvoicesAccumulator,
    config: &Config,
    full_node_data: &mut FullNodeData,
) -> Result<(), Error> {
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

    let mut current_index = index_helper.first_index;
    let mut new_first_index = i64::MAX;
    let mut loop_count = 0;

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

        for invoice in holdinvoices {
            if invoice.state() == InvoiceState::Cancelled {
                continue;
            }
            if invoice.state() != InvoiceState::Paid {
                if invoice.id < new_first_index {
                    new_first_index = invoice.id;
                }
                continue;
            }

            let Some(inv_paid_at) = invoice.settled_at else {
                log::warn!(
                    "Skipping malformed paid hold invoice {}: missing settled_at",
                    invoice.id
                );
                continue;
            };

            if inv_paid_at >= invoices_acc.cutoff_timestamp {
                let msats_received = match sum_paid_hold_htlcs_msat(invoice.id, &invoice.htlcs) {
                    Ok(msats) => msats,
                    Err(e) => {
                        log::warn!("Skipping malformed hold invoice {}: {e}", invoice.id);
                        continue;
                    }
                };
                full_node_data.totals.invoices.count += 1;

                if invoice.id < new_first_index {
                    new_first_index = invoice.id;
                }
                accumulate_msat(
                    &mut full_node_data.totals.invoices.amount_received_msat,
                    msats_received,
                );

                if let Some(if_amt) = config.invoices_filter_amt_msat {
                    if msats_received <= if_amt {
                        full_node_data.invoices_filter_stats.filter_count += 1;
                        full_node_data.invoices_filter_stats.filter_amt_sum_msat += msats_received;

                        continue;
                    }
                }

                // Save the bolt11 in the description field and only decode the description after
                // limit is applied
                let description = Some(invoice.invoice);

                invoices_acc.holdinvoices_map.insert(
                    invoice.id,
                    Invoices {
                        paid_at: invoice.settled_at.unwrap(),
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
                    },
                );
            }
        }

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
        if invoice.label == "holdinvoice" {
            if let Some(description) = &invoice.description {
                let decoded_invoice = match Bolt11Invoice::from_str(description) {
                    Ok(o) => o,
                    Err(e) => {
                        log::warn!(
                            "Could not decode bolt11 `{description}`, if this is NOT your one CLN \
                    invoice with the label `holdinvoice`, please report this error: {e}"
                        );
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
fn build_invoices_table(
    invoices_acc: &mut InvoicesAccumulator,
    invoices: Vec<ListinvoicesInvoices>,
    full_node_data: &mut FullNodeData,
    config: &Config,
) {
    for invoice in invoices.into_iter().rev() {
        if ListinvoicesInvoicesStatus::PAID == invoice.status {
            let Some(updated_index) = invoice.updated_index else {
                continue;
            };
            let Some(inv_paid_at) = invoice.paid_at else {
                continue;
            };
            if invoices_acc.invoices_map.contains_key(&updated_index) {
                continue;
            }
            if invoices_acc.filtered_set.contains(&updated_index) {
                continue;
            }
            if inv_paid_at <= invoices_acc.oldest_updated {
                invoices_acc.oldest_updated = inv_paid_at;
            }
            if inv_paid_at >= invoices_acc.cutoff_timestamp {
                full_node_data.totals.invoices.count += 1;

                let msats_received = Amount::msat(&invoice.amount_received_msat.unwrap());

                accumulate_msat(
                    &mut full_node_data.totals.invoices.amount_received_msat,
                    msats_received,
                );

                if let Some(if_amt) = config.invoices_filter_amt_msat {
                    if msats_received <= if_amt {
                        full_node_data.invoices_filter_stats.filter_count += 1;
                        full_node_data.invoices_filter_stats.filter_amt_sum_msat += msats_received;
                        invoices_acc.filtered_set.insert(updated_index);

                        continue;
                    }
                }

                invoices_acc.invoices_map.insert(
                    updated_index,
                    Invoices {
                        paid_at: inv_paid_at,
                        label: invoice.label,
                        msats_received,
                        sats_received: rounded_div_u64(msats_received, 1_000),
                        description: invoice.description,
                        payment_hash: invoice.payment_hash.to_string(),
                        preimage: hex_encode(&invoice.payment_preimage.unwrap().to_vec()),
                    },
                );
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
pub fn format_invoices(
    config: &Config,
    full_node_data: &mut FullNodeData,
) -> Result<String, Error> {
    let count = full_node_data.invoices.len();
    let mut invoicestable = Table::new(&full_node_data.invoices);
    config.flow_style.apply(&mut invoicestable);
    for head in InvoicesColumns::iter() {
        if !config.invoices_columns.contains(&head) {
            invoicestable.with(Remove::column(ByColumnName::new(head.to_string())));
        }
    }
    let headers = invoicestable
        .get_records()
        .iter_rows()
        .next()
        .unwrap()
        .iter()
        .map(|s| InvoicesColumns::parse_column(s.text()).unwrap())
        .collect::<Vec<InvoicesColumns>>();
    let records = invoicestable.get_records_mut();
    if headers.len() != config.invoices_columns.len() {
        return Err(anyhow!(
            "Error formatting invoices! Length difference detected: {} {}",
            InvoicesColumns::to_list_string(&headers),
            InvoicesColumns::to_list_string(&config.invoices_columns)
        ));
    }
    sort_columns(records, &headers, &config.invoices_columns);

    for numerical in InvoicesColumns::NUMERICAL {
        invoicestable
            .with(Modify::new(ByColumnName::new(numerical.to_string())).with(Alignment::right()));
        invoicestable.with(
            Modify::new(ByColumnName::new(numerical.to_string()).not(Rows::first())).with(
                Format::content(|s| u64_to_sat_string(config, s.parse::<u64>().unwrap()).unwrap()),
            ),
        );
    }

    if config.max_desc_length < 0 {
        invoicestable.with(
            Modify::new(
                ByColumnName::new(InvoicesColumns::description.to_string()).not(Rows::first()),
            )
            .with(Format::content(replace_escaping_chars))
            .with(
                Width::wrap(usize::try_from(config.max_desc_length.unsigned_abs())?)
                    .keep_words(true),
            ),
        );
    } else {
        invoicestable.with(
            Modify::new(
                ByColumnName::new(InvoicesColumns::description.to_string()).not(Rows::first()),
            )
            .with(Format::content(replace_escaping_chars))
            .with(Width::truncate(usize::try_from(config.max_desc_length)?).suffix("[..]")),
        );
    }

    if config.max_label_length < 0 {
        invoicestable.with(
            Modify::new(ByColumnName::new(InvoicesColumns::label.to_string()).not(Rows::first()))
                .with(
                    Width::wrap(usize::try_from(config.max_label_length.unsigned_abs())?)
                        .keep_words(true),
                ),
        );
    } else {
        invoicestable.with(
            Modify::new(ByColumnName::new(InvoicesColumns::label.to_string()).not(Rows::first()))
                .with(Width::truncate(usize::try_from(config.max_label_length)?).suffix("[..]")),
        );
    }

    invoicestable.with(
        Modify::new(ByColumnName::new(InvoicesColumns::paid_at.to_string()).not(Rows::first()))
            .with(Format::content(|timestamp| {
                timestamp_to_localized_datetime_string(config, timestamp.parse::<u64>().unwrap())
                    .unwrap_or("ERROR".to_owned())
            })),
    );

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
            u64_to_sat_string(
                config,
                rounded_div_u64(
                    full_node_data.invoices_filter_stats.filter_amt_sum_msat,
                    1_000
                )
            )?
        );
        invoicestable.with(Panel::footer(filter_sum_result));
    }

    if let Some(inv_total) = full_node_data.totals.invoices.amount_received_msat {
        let invoices_total = format!(
            "\nTotal of {} invoices in the last {}h: {} sats_received",
            full_node_data.totals.invoices.count,
            config.invoices,
            u64_to_sat_string(config, rounded_div_u64(inv_total, 1000))?,
        );
        invoicestable.with(Panel::footer(invoices_total));
    }

    let mut result = format!(
        "\n\ninvoices (last {}h, limit: {}):\n",
        config.invoices,
        if config.invoices_limit > 0 {
            format!("{}/{}", count, config.invoices_limit)
        } else {
            "off".to_owned()
        }
    );
    writeln!(result, "{invoicestable}")?;

    Ok(result)
}
