extern crate serde_json;

use std::time::Duration;
#[cfg(feature = "hold")]
use std::{path::PathBuf, str::FromStr};

use anyhow::anyhow;
#[cfg(feature = "hold")]
use cln_plugin::Plugin;
use cln_plugin::{
    Builder,
    options::{
        ConfigOption,
        DefaultBooleanConfigOption,
        DefaultIntegerConfigOption,
        DefaultStringConfigOption,
        StringConfigOption,
    },
};
#[cfg(feature = "hold")]
use cln_rpc::{ClnRpc, model::requests::ListconfigsRequest};
use config::setconfig_callback;
use structs::PluginState;
use summary::summary;
use tasks::summars_refreshalias;
use tokio::{self, time};
#[cfg(feature = "hold")]
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity};

use crate::{
    config::get_startup_options,
    structs::{
        ClosedChannelsColumns,
        ForwardsColumns,
        InvoicesColumns,
        Opt,
        PaysColumns,
        SummaryColumns,
        TableColumn,
    },
};
#[cfg(feature = "hold")]
use crate::{
    hold::hold_client::HoldClient,
    util::{format_host_port, make_rpc_path},
};

mod config;
mod forwards;
mod invoices;
mod pays;
mod structs;
mod summary;
mod tasks;
mod util;

#[cfg(feature = "hold")]
pub mod hold {
    tonic::include_proto!("hold");
}

#[allow(clippy::too_many_lines)]
#[allow(clippy::cast_possible_wrap)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), anyhow::Error> {
    if std::env::var_os("CLN_PLUGIN_LOG").is_none() {
        unsafe {
            std::env::set_var(
                "CLN_PLUGIN_LOG",
                "cln_plugin=info,cln_rpc=info,summars=trace,warn",
            );
        }
    }
    log_panics::init();
    let state = PluginState::new();
    let default_config = state.config.lock().clone();

    let default_columns = SummaryColumns::to_list_string(&default_config.columns);
    let opt_columns: DefaultStringConfigOption = ConfigOption::new_str_with_default(
        Opt::Columns.as_key(),
        &default_columns,
        "Comma-separated list of enabled columns in the channels table. Valid columns: \
        `GRAPH_SATS,PERC_US,OUT_SATS,IN_SATS,TOTAL_SATS,SCID,MIN_HTLC,MAX_HTLC,FLAG,BASE,IN_BASE,\
        PPM,IN_PPM,ALIAS,PEER_ID,UPTIME,HTLCS,STATE,PING`.",
    )
    .dynamic();

    let opt_closed_channels: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::ClosedChannels.as_key(),
        default_config.closed_channels as i64,
        "Show the last x closed channels.",
    )
    .dynamic();

    let default_closed_channels_columns =
        ClosedChannelsColumns::to_list_string(&default_config.closed_channels_columns);
    let opt_closed_channels_columns: DefaultStringConfigOption =
        ConfigOption::new_str_with_default(
            Opt::ClosedChannelsColumns.as_key(),
            &default_closed_channels_columns,
            "Comma-separated list of enabled columns in the closed channels table. Valid columns: \
            `LAST_CONNECT,OUT_SATS,IN_SATS,TOTAL_SATS,SCID,PRIVATE,ALIAS,PEER_ID,HTLCS_SENT,\
            CLOSE_CAUSE`.",
        )
        .dynamic();

    let default_sort_col = default_config.sort_by.to_string();
    let opt_sort_by: DefaultStringConfigOption = ConfigOption::new_str_with_default(
        Opt::SortBy.as_key(),
        &default_sort_col,
        "Sort the channels table by column name. Add `-` before the column name to reverse the \
        sort order. Valid values: `PERC_US,OUT_SATS,IN_SATS,TOTAL_SATS,SCID,MIN_HTLC,MAX_HTLC,\
        FLAG,BASE,IN_BASE,PPM,IN_PPM,ALIAS,PEER_ID,UPTIME,HTLCS,STATE,PING`.",
    )
    .dynamic();

    let opt_exclude_channel_states: StringConfigOption = ConfigOption::new_str_no_default(
        Opt::ExcludeChannelStates.as_key(),
        "Exclude channels in the given states from the channels table. Use a comma-separated \
        list of: `OPENING,AWAIT_LOCK,OK,SHUTTING_DOWN,CLOSINGD_SIGEX,CLOSINGD_DONE,\
        AWAIT_UNILATERAL,FUNDING_SPEND,ONCHAIN,DUAL_OPEN,DUAL_COMMITTED,DUAL_COMMIT_RDY,\
        DUAL_AWAIT,AWAIT_SPLICE,CLOSED`, `PUBLIC` or `PRIVATE`, or `ONLINE` or `OFFLINE`.",
    )
    .dynamic();

    let opt_forwards: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::Forwards.as_key(),
        default_config.forwards as i64,
        "Show successful forwards from the last x hours.",
    )
    .dynamic();

    let opt_forwards_limit: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::ForwardsLimit.as_key(),
        default_config.forwards_limit as i64,
        "Limit the forwards table to the last x entries.",
    )
    .dynamic();

    let default_forwards_columns =
        ForwardsColumns::to_list_string(&default_config.forwards_columns);
    let opt_forwards_columns: DefaultStringConfigOption = ConfigOption::new_str_with_default(
        Opt::ForwardsColumns.as_key(),
        &default_forwards_columns,
        "Comma-separated list of enabled columns in the forwards table. Valid columns: \
        `received_time,resolved_time,in_channel,out_channel,in_alias,out_alias,\
        in_sats,in_msats,out_sats,out_msats,fee_sats,fee_msats,eff_fee_ppm`.",
    )
    .dynamic();

    let opt_forwards_filter_amt: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::ForwardsFilterAmt.as_key(),
        default_config
            .forwards_filter_amt_msat
            .map_or(-1, |v| v as i64),
        "Filter out forwards with an in amount less than or equal to x msat.",
    )
    .dynamic();

    let opt_forwards_filter_fee: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::ForwardsFilterFee.as_key(),
        default_config
            .forwards_filter_fee_msat
            .map_or(-1, |v| v as i64),
        "Filter out forwards with a fee amount less than or equal to x msat.",
    )
    .dynamic();

    let opt_pays: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::Pays.as_key(),
        default_config.pays as i64,
        "Show successful payments from the last x hours.",
    )
    .dynamic();

    let opt_pays_limit: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::PaysLimit.as_key(),
        default_config.pays_limit as i64,
        "Limit the pays table to the last x entries.",
    )
    .dynamic();

    let default_pays_columns = PaysColumns::to_list_string(&default_config.pays_columns);
    let opt_pays_columns: DefaultStringConfigOption = ConfigOption::new_str_with_default(
        Opt::PaysColumns.as_key(),
        &default_pays_columns,
        "Comma-separated list of enabled columns in the pays table. Valid columns: \
        `completed_at,payment_hash,sats_requested,msats_requested,sats_sent,msats_sent,\
        fee_sats,fee_msats,destination,description,preimage`.",
    )
    .dynamic();

    let opt_max_desc_length: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::MaxDescLength.as_key(),
        default_config.max_desc_length,
        "Maximum length of a payment or invoice description.",
    )
    .dynamic();

    let opt_invoices: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::Invoices.as_key(),
        default_config.invoices as i64,
        "Show paid invoices from the last x hours.",
    )
    .dynamic();

    let opt_invoices_limit: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::InvoicesLimit.as_key(),
        default_config.invoices_limit as i64,
        "Limit the invoices table to the last x entries.",
    )
    .dynamic();

    let default_invoices_columns =
        InvoicesColumns::to_list_string(&default_config.invoices_columns);
    let opt_invoices_columns: DefaultStringConfigOption = ConfigOption::new_str_with_default(
        Opt::InvoicesColumns.as_key(),
        &default_invoices_columns,
        "Comma-separated list of enabled columns in the invoices table. Valid columns: \
        `paid_at,label,description,sats_received,msats_received,payment_hash,preimage`.",
    )
    .dynamic();

    let opt_max_label_length: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::MaxLabelLength.as_key(),
        default_config.max_label_length,
        "Maximum length of an invoice label.",
    )
    .dynamic();

    let opt_invoices_filter_amt: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::InvoicesFilterAmt.as_key(),
        default_config
            .invoices_filter_amt_msat
            .map_or(-1, |v| v as i64),
        "Filter out invoices with a received amount less than or equal to x msat.",
    )
    .dynamic();

    let default_locale = default_config.locale.to_string();
    let opt_locale: DefaultStringConfigOption = ConfigOption::new_str_with_default(
        Opt::Locale.as_key(),
        &default_locale,
        "Set the locale for number and date formatting.",
    )
    .dynamic();

    let opt_refresh_alias: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::RefreshAlias.as_key(),
        default_config.refresh_alias as i64,
        "Hours between refreshes of node aliases in memory.",
    )
    .dynamic();

    let opt_max_alias_length: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::MaxAliasLength.as_key(),
        default_config.max_alias_length,
        "Maximum length of an alias or payment destination.",
    )
    .dynamic();

    let opt_availability_interval: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::AvailabilityInterval.as_key(),
        default_config.availability_interval as i64,
        "Seconds between availability calculations.",
    )
    .dynamic();

    let opt_availability_window: DefaultIntegerConfigOption = ConfigOption::new_i64_with_default(
        Opt::AvailabilityWindow.as_key(),
        default_config.availability_window as i64,
        "Time window in hours to average availability.",
    )
    .dynamic();

    let opt_utf8: DefaultBooleanConfigOption = ConfigOption::new_bool_with_default(
        Opt::Utf8.as_key(),
        default_config.utf8,
        "Enable or disable UTF-8 characters in node aliases and `GRAPH_SATS`.",
    )
    .dynamic();

    let default_style = default_config.style.to_string();
    let opt_style: DefaultStringConfigOption = ConfigOption::new_str_with_default(
        Opt::Style.as_key(),
        &default_style,
        "Set the table style for the channels and closed channels tables.",
    )
    .dynamic();

    let default_flow_style = default_config.flow_style.to_string();
    let opt_flow_style: DefaultStringConfigOption = ConfigOption::new_str_with_default(
        Opt::FlowStyle.as_key(),
        &default_flow_style,
        "Set the table style for the flow tables (forwards, pays, and invoices).",
    )
    .dynamic();

    let opt_json: DefaultBooleanConfigOption = ConfigOption::new_bool_with_default(
        Opt::Json.as_key(),
        default_config.json,
        "Return output in JSON format.",
    )
    .dynamic();

    let confplugin = match Builder::new(tokio::io::stdin(), tokio::io::stdout())
        .option(opt_columns)
        .option(opt_closed_channels)
        .option(opt_closed_channels_columns)
        .option(opt_sort_by)
        .option(opt_exclude_channel_states)
        .option(opt_forwards)
        .option(opt_forwards_limit)
        .option(opt_forwards_columns)
        .option(opt_forwards_filter_amt)
        .option(opt_forwards_filter_fee)
        .option(opt_pays)
        .option(opt_pays_limit)
        .option(opt_pays_columns)
        .option(opt_max_desc_length)
        .option(opt_invoices)
        .option(opt_invoices_limit)
        .option(opt_invoices_columns)
        .option(opt_max_label_length)
        .option(opt_invoices_filter_amt)
        .option(opt_locale)
        .option(opt_refresh_alias)
        .option(opt_max_alias_length)
        .option(opt_availability_interval)
        .option(opt_availability_window)
        .option(opt_utf8)
        .option(opt_style)
        .option(opt_flow_style)
        .option(opt_json)
        .setconfig_callback(setconfig_callback)
        .rpcmethod(
            "summars",
            "Show a summary of your channels. It can also show closed channels, recent forwards, \
            payments, and paid invoices.",
            summary,
        )
        .rpcmethod(
            "summars-refreshalias",
            "Refresh the peer alias cache manually.",
            summars_refreshalias,
        )
        .dynamic()
        .configure()
        .await?
    {
        Some(plugin) => {
            match get_startup_options(&plugin, &state) {
                Ok(()) => &(),
                Err(e) => return plugin.disable(format!("{e}").as_str()).await,
            };
            log::info!("read startup options done");

            plugin
        }
        None => return Err(anyhow!("Error configuring the plugin!")),
    };
    match confplugin.start(state).await {
        Ok(plugin) => {
            #[cfg(feature = "hold")]
            match check_hold_support(&plugin).await {
                Ok(()) => {
                    log::info!("Hold support activated");
                }
                Err(e) => log::info!("Hold support not activated: {e}"),
            }

            log::info!("starting uptime task");
            let plugin_clone_avail = plugin.clone();
            tokio::spawn(async move {
                loop {
                    match tasks::trace_availability(plugin_clone_avail.clone()).await {
                        Ok(()) => break,
                        Err(e) => {
                            log::warn!("Error in trace_availability thread: {e}");
                            time::sleep(Duration::from_secs(60)).await;
                        }
                    }
                }
            });

            log::info!("starting refresh alias task");
            let plugin_clone_alias = plugin.clone();
            tokio::spawn(async move {
                loop {
                    let sleep_time = match tasks::refresh_alias(plugin_clone_alias.clone()).await {
                        Ok(s) => s,
                        Err(e) => {
                            log::warn!("Error in refresh_alias thread: {e}");
                            60
                        }
                    };
                    time::sleep(Duration::from_secs(sleep_time)).await;
                }
            });
            plugin.join().await
        }
        Err(e) => Err(anyhow!("Error starting the plugin: {e}")),
    }
}

#[cfg(feature = "hold")]
async fn check_hold_support(plugin: &Plugin<PluginState>) -> Result<(), anyhow::Error> {
    let rpc_path = make_rpc_path(plugin);
    let mut rpc = ClnRpc::new(&rpc_path).await?;
    let hold_grpc_host_response: serde_json::Value = rpc
        .call_raw(
            "listconfigs",
            &ListconfigsRequest {
                config: Some("hold-grpc-host".to_owned()),
            },
        )
        .await?;

    let Some(hold_grpc_host_configs) = hold_grpc_host_response.get("configs") else {
        return Err(anyhow!("Unsupported listconfigs response!"));
    };
    let Some(hold_grpc_host_config) = hold_grpc_host_configs.get("hold-grpc-host") else {
        return Err(anyhow!("hold-grpc-host config not found"));
    };
    let Some(hold_grpc_host_value) = hold_grpc_host_config.get("value_str") else {
        return Err(anyhow!("hold-grpc-host config not a string"));
    };
    let Some(hold_grpc_host) = hold_grpc_host_value.as_str() else {
        return Err(anyhow!("hold-grpc-host config not convertible to string"));
    };

    let hold_grpc_port_response: serde_json::Value = rpc
        .call_raw(
            "listconfigs",
            &ListconfigsRequest {
                config: Some("hold-grpc-port".to_owned()),
            },
        )
        .await?;
    let Some(hold_grpc_port_configs) = hold_grpc_port_response.get("configs") else {
        return Err(anyhow!("Unsupported listconfigs response!"));
    };
    let Some(hold_grpc_port_config) = hold_grpc_port_configs.get("hold-grpc-port") else {
        return Err(anyhow!("hold-grpc-port config not found"));
    };
    let Some(hold_grpc_port_value) = hold_grpc_port_config.get("value_int") else {
        return Err(anyhow!("hold-grpc-port config not a number"));
    };
    let hold_grpc_port = if let Some(hgh) = hold_grpc_port_value.as_u64() {
        u16::try_from(hgh)?
    } else {
        return Err(anyhow!("hold-grpc-port config not convertible to integer"));
    };

    let cert_dir = PathBuf::from_str(&plugin.configuration().lightning_dir)?.join("hold");

    log::debug!("Searching {} for hold plugin certs", cert_dir.display());

    let mut retries = 10;

    let mut ca_cert;
    let mut client_cert;
    let client_key;

    loop {
        retries -= 1;
        if retries < 0 {
            return Err(anyhow!(
                "Could not find hold plugin certs in {}",
                cert_dir.display()
            ));
        }

        ca_cert = match tokio::fs::read(cert_dir.join("ca.pem")).await {
            Ok(o) => o,
            Err(_e) => {
                time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        client_cert = match tokio::fs::read(cert_dir.join("client.pem")).await {
            Ok(o) => o,
            Err(_e) => {
                time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        client_key = match tokio::fs::read(cert_dir.join("client-key.pem")).await {
            Ok(o) => o,
            Err(_e) => {
                time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        break;
    }

    let identity = Identity::from_pem(client_cert, client_key);

    let ca = Certificate::from_pem(ca_cert);

    let tls_config = ClientTlsConfig::new()
        .ca_certificate(ca)
        .identity(identity)
        .domain_name("hold");

    let hold_channel = Endpoint::from_shared(format!(
        "https://{}",
        format_host_port(hold_grpc_host, hold_grpc_port)
    ))?
    .tls_config(tls_config)?
    .keep_alive_while_idle(true)
    .connect_lazy();
    *plugin.state().hold_client.lock() = Some(HoldClient::new(hold_channel));

    Ok(())
}
