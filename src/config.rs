use std::str::FromStr;

use anyhow::{Error, anyhow};
use cln_plugin::{
    ConfiguredPlugin,
    Plugin,
    options::{self},
};
use cln_rpc::RpcError;
use icu_locale::Locale;
use jiff::Timestamp;
use serde_json::json;
use strum::IntoEnumIterator;

use crate::{
    PluginState,
    structs::{
        ChannelVisibility,
        ClosedChannelsColumns,
        Config,
        ConnectionStatus,
        ExcludeStates,
        ForwardsColumns,
        InvoicesColumns,
        Opt,
        PaysColumns,
        ShortChannelState,
        Styles,
        SummaryColumns,
        TableColumn,
    },
};

pub async fn setconfig_callback(
    plugin: Plugin<PluginState>,
    args: serde_json::Value,
) -> Result<serde_json::Value, Error> {
    let name = args
        .get("config")
        .ok_or_else(|| anyhow!("Bad CLN object. No option name found!"))?
        .as_str()
        .ok_or_else(|| anyhow!("Bad CLN object. Option name not a string!"))?;
    let value = args
        .get("val")
        .ok_or_else(|| anyhow!("Bad CLN object. No value found for option: {name}"))?;

    let opt = Opt::from_key(name)?;

    let opt_value = parse_option(opt, value).map_err(|e| {
        anyhow!(json!(RpcError {
            code: Some(-32602),
            message: e.to_string(),
            data: None
        }))
    })?;

    let mut config = plugin.state().config.lock();
    let mut updated_config = config.clone();

    check_option(&mut updated_config, opt, &opt_value).map_err(|e| {
        anyhow!(json!(RpcError {
            code: Some(-32602),
            message: e.to_string(),
            data: None
        }))
    })?;

    plugin.set_option_str(name, opt_value).map_err(|e| {
        anyhow!(json!(RpcError {
            code: Some(-32602),
            message: e.to_string(),
            data: None
        }))
    })?;

    *config = updated_config;

    Ok(json!({}))
}

fn parse_option(opt: Opt, value: &serde_json::Value) -> Result<options::Value, Error> {
    match opt {
        Opt::ClosedChannels
        | Opt::Forwards
        | Opt::ForwardsLimit
        | Opt::ForwardsFilterAmt
        | Opt::ForwardsFilterFee
        | Opt::Pays
        | Opt::PaysLimit
        | Opt::MaxDescLength
        | Opt::Invoices
        | Opt::InvoicesLimit
        | Opt::MaxLabelLength
        | Opt::InvoicesFilterAmt
        | Opt::RefreshAlias
        | Opt::MaxAliasLength
        | Opt::AvailabilityInterval
        | Opt::AvailabilityWindow => {
            if let Some(n_i64) = value.as_i64() {
                return Ok(options::Value::Integer(n_i64));
            } else if let Some(n_str) = value.as_str() {
                if let Ok(n_neg_i64) = n_str.parse::<i64>() {
                    return Ok(options::Value::Integer(n_neg_i64));
                }
            }
            Err(anyhow!("{} is not a valid integer!", opt.as_key()))
        }
        Opt::Utf8 | Opt::Json => {
            if let Some(n_bool) = value.as_bool() {
                return Ok(options::Value::Boolean(n_bool));
            } else if let Some(n_str) = value.as_str() {
                if let Ok(n_str_bool) = n_str.parse::<bool>() {
                    return Ok(options::Value::Boolean(n_str_bool));
                }
            }
            Err(anyhow!("{} is not a valid boolean!", opt.as_key()))
        }
        _ => {
            if value.is_string() {
                Ok(options::Value::String(value.as_str().unwrap().to_owned()))
            } else {
                Err(anyhow!("{} is not a valid string!", opt.as_key()))
            }
        }
    }
}

fn parse_sort_input(input: &str) -> Result<(SummaryColumns, bool), Error> {
    let reverse = input.starts_with('-');
    let input_sane = if reverse {
        input[1..].to_ascii_lowercase()
    } else {
        input.to_ascii_lowercase()
    };

    if input_sane.eq("graph_sats") {
        Err(anyhow!(
            "Can not sort by `GRAPH_SATS`, use `IN_SATS`, `OUT_SATS` or `TOTAL_SATS` instead!"
        ))
    } else {
        match SummaryColumns::parse_column(&input_sane) {
            Ok(col) => Ok((col, reverse)),
            _ => Err(anyhow!(
                "`{}` is invalid. Can only sort by valid columns. Must be one of: {}",
                input.to_ascii_uppercase(),
                SummaryColumns::iter()
                    .filter(|t| t != &SummaryColumns::GRAPH_SATS)
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
}

fn validate_exclude_states_input(input: &str) -> Result<ExcludeStates, Error> {
    let cleaned_input: String = input
        .chars()
        .filter(|&c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase();
    let split_input: Vec<&str> = cleaned_input.split(',').filter(|s| !s.is_empty()).collect();
    if split_input.contains(&"PUBLIC") && split_input.contains(&"PRIVATE") {
        return Err(anyhow!("Can only filter `PUBLIC` OR `PRIVATE`, not both."));
    }
    if split_input.contains(&"ONLINE") && split_input.contains(&"OFFLINE") {
        return Err(anyhow!("Can only filter `ONLINE` OR `OFFLINE`, not both."));
    }
    let mut parsed_input = Vec::new();
    let mut parsed_visibility = None;
    let mut parsed_connection_status = None;
    for i in &split_input {
        match ShortChannelState::from_str(i) {
            Ok(state) => {
                parsed_input.push(state);
            }
            _ => {
                if i.eq(&"PUBLIC") {
                    parsed_visibility = Some(ChannelVisibility::Public);
                } else if i.eq(&"PRIVATE") {
                    parsed_visibility = Some(ChannelVisibility::Private);
                } else if i.eq(&"ONLINE") {
                    parsed_connection_status = Some(ConnectionStatus::Online);
                } else if i.eq(&"OFFLINE") {
                    parsed_connection_status = Some(ConnectionStatus::Offline);
                } else {
                    return Err(anyhow!("Could not parse channel state: `{i}`"));
                }
            }
        }
    }
    Ok(ExcludeStates {
        channel_states: parsed_input,
        channel_visibility: parsed_visibility,
        connection_status: parsed_connection_status,
    })
}

fn validate_u64_input(
    n: u64,
    var_name: &str,
    gteq: u64,
    check_valid_time: bool,
) -> Result<u64, Error> {
    if n < gteq {
        return Err(anyhow!(
            "{var_name} must be greater than or equal to {gteq}"
        ));
    }

    if check_valid_time && !is_valid_hour_timestamp(n) {
        return Err(anyhow!(
            "{} needs to be a positive number and smaller than {}, \
            not `{}`.",
            var_name,
            Timestamp::now().as_second().unsigned_abs() / 60 / 60,
            n
        ));
    }

    Ok(n)
}

#[allow(clippy::cast_sign_loss)]
fn validate_i64_as_u64_input(n: i64) -> Option<u64> {
    if n < 0 { None } else { Some(n as u64) }
}

fn validate_i64_input_absolute(n: i64, var_name: &str, gteq: u64) -> Result<i64, Error> {
    if n.unsigned_abs() < gteq {
        return Err(anyhow!("{var_name} must be <= -{gteq} or >= {gteq}"));
    }

    Ok(n)
}

fn options_value_to_u64(
    name: &str,
    value: i64,
    gteq: u64,
    check_valid_time: bool,
) -> Result<u64, Error> {
    if value >= 0 {
        validate_u64_input(value.unsigned_abs(), name, gteq, check_valid_time)
    } else {
        Err(anyhow!(
            "{name} needs to be a positive number and not `{value}`."
        ))
    }
}

fn options_value_to_usize(name: &str, value: i64) -> Result<usize, Error> {
    if value >= 0 {
        Ok(usize::try_from(value)?)
    } else {
        Err(anyhow!(
            "{name} needs to be a positive number and not `{value}`."
        ))
    }
}

pub fn validateargs(args: serde_json::Value, config: &mut Config) -> Result<(), Error> {
    match args {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                let opt = Opt::from_key(&key)?;

                if opt.is_internal() {
                    return Err(anyhow!(
                        "Setting {key} here does not make sense, please use a longer-lasting \
                        method!"
                    ));
                }

                let parsed = parse_option(opt, &value)?;
                check_option(config, opt, &parsed)?;
            }
        }
        serde_json::Value::Array(arr) if arr.is_empty() => {}
        serde_json::Value::Array(_) => {
            return Err(anyhow!(
                "Positional arguments are not supported; please pass named key=value arguments!"
            ));
        }
        serde_json::Value::Null => {}
        _ => return Err(anyhow!("Invalid arguments format!")),
    }

    check_options_dependencies(config)?;

    Ok(())
}

pub fn get_startup_options(
    plugin: &ConfiguredPlugin<PluginState, tokio::io::Stdin, tokio::io::Stdout>,
    state: &PluginState,
) -> Result<(), Error> {
    {
        let mut config = state.config.lock();

        for opt in Opt::iter() {
            if let Some(opt_val) = plugin.option_str(opt.as_key())? {
                check_option(&mut config, opt, &opt_val)?;
            }
        }
    }
    Ok(())
}

fn check_option(config: &mut Config, opt: Opt, value: &options::Value) -> Result<(), Error> {
    match opt {
        Opt::Columns => {
            config.columns = SummaryColumns::parse_columns(value.as_str().unwrap())?;
        }
        Opt::ClosedChannels => {
            config.closed_channels = options_value_to_usize(opt.as_key(), value.as_i64().unwrap())?;
        }
        Opt::ClosedChannelsColumns => {
            config.closed_channels_columns =
                ClosedChannelsColumns::parse_columns(value.as_str().unwrap())?;
        }
        Opt::SortBy => {
            (config.sort_by, config.sort_reverse) = parse_sort_input(value.as_str().unwrap())?;
        }
        Opt::ExcludeChannelStates => {
            config.exclude_channel_states = validate_exclude_states_input(value.as_str().unwrap())?;
        }
        Opt::Forwards => {
            config.forwards = options_value_to_u64(opt.as_key(), value.as_i64().unwrap(), 0, true)?;
        }
        Opt::ForwardsLimit => {
            config.forwards_limit = options_value_to_usize(opt.as_key(), value.as_i64().unwrap())?;
        }
        Opt::ForwardsColumns => {
            config.forwards_columns = ForwardsColumns::parse_columns(value.as_str().unwrap())?;
        }
        Opt::ForwardsFilterAmt => {
            config.forwards_filter_amt_msat = validate_i64_as_u64_input(value.as_i64().unwrap());
        }
        Opt::ForwardsFilterFee => {
            config.forwards_filter_fee_msat = validate_i64_as_u64_input(value.as_i64().unwrap());
        }
        Opt::Pays => {
            config.pays = options_value_to_u64(opt.as_key(), value.as_i64().unwrap(), 0, true)?;
        }
        Opt::PaysLimit => {
            config.pays_limit = options_value_to_usize(opt.as_key(), value.as_i64().unwrap())?;
        }
        Opt::PaysColumns => {
            config.pays_columns = PaysColumns::parse_columns(value.as_str().unwrap())?;
        }
        Opt::MaxDescLength => {
            config.max_desc_length =
                validate_i64_input_absolute(value.as_i64().unwrap(), opt.as_key(), 5)?;
        }
        Opt::Invoices => {
            config.invoices = options_value_to_u64(opt.as_key(), value.as_i64().unwrap(), 0, true)?;
        }
        Opt::InvoicesLimit => {
            config.invoices_limit = options_value_to_usize(opt.as_key(), value.as_i64().unwrap())?;
        }
        Opt::InvoicesColumns => {
            config.invoices_columns = InvoicesColumns::parse_columns(value.as_str().unwrap())?;
        }
        Opt::MaxLabelLength => {
            config.max_label_length =
                validate_i64_input_absolute(value.as_i64().unwrap(), opt.as_key(), 5)?;
        }
        Opt::InvoicesFilterAmt => {
            config.invoices_filter_amt_msat = validate_i64_as_u64_input(value.as_i64().unwrap());
        }
        Opt::Locale => {
            config.locale = match Locale::from_str(value.as_str().unwrap()) {
                Ok(l) => l,
                Err(e) => {
                    return Err(anyhow!(
                        "`{}` is not a valid locale: {}",
                        value.as_str().unwrap(),
                        e
                    ));
                }
            }
        }
        Opt::RefreshAlias => {
            let hours = options_value_to_u64(opt.as_key(), value.as_i64().unwrap(), 1, false)?;
            if hours.checked_mul(60 * 60).is_none() {
                return Err(anyhow!(
                    "{} is too large: `{hours}` hours overflows seconds.",
                    opt.as_key()
                ));
            }
            config.refresh_alias = hours;
        }
        Opt::MaxAliasLength => {
            config.max_alias_length =
                validate_i64_input_absolute(value.as_i64().unwrap(), opt.as_key(), 5)?;
        }
        Opt::AvailabilityInterval => {
            config.availability_interval =
                options_value_to_u64(opt.as_key(), value.as_i64().unwrap(), 1, false)?;
        }
        Opt::AvailabilityWindow => {
            config.availability_window =
                options_value_to_u64(opt.as_key(), value.as_i64().unwrap(), 1, false)?;
        }
        Opt::Utf8 => config.utf8 = value.as_bool().unwrap(),
        Opt::Style => config.style = Styles::from_str(value.as_str().unwrap())?,
        Opt::FlowStyle => config.flow_style = Styles::from_str(value.as_str().unwrap())?,
        Opt::Json => config.json = value.as_bool().unwrap(),
        // _ => return Err(anyhow!("Unknown option: {name}")),
    }
    Ok(())
}

fn check_options_dependencies(config: &Config) -> Result<(), Error> {
    if config.forwards_limit > 0 && config.forwards == 0 {
        return Err(anyhow!(
            "You must set `{}` for `{}` to have an effect!",
            Opt::Forwards.as_key(),
            Opt::ForwardsLimit.as_key()
        ));
    }
    if config.pays_limit > 0 && config.pays == 0 {
        return Err(anyhow!(
            "You must set `{}` for `{}` to have an effect!",
            Opt::Pays.as_key(),
            Opt::PaysLimit.as_key()
        ));
    }
    if config.invoices_limit > 0 && config.invoices == 0 {
        return Err(anyhow!(
            "You must set `{}` for `{}` to have an effect!",
            Opt::Invoices.as_key(),
            Opt::InvoicesLimit.as_key()
        ));
    }
    Ok(())
}

fn is_valid_hour_timestamp(val: u64) -> bool {
    val.checked_mul(60 * 60)
        .is_some_and(|secs| Timestamp::now().as_second().unsigned_abs() > secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_valid_hour_timestamp_overflow() {
        assert!(is_valid_hour_timestamp(0));
        assert!(is_valid_hour_timestamp(24));
        assert!(!is_valid_hour_timestamp(u64::MAX));
        assert!(!is_valid_hour_timestamp(i64::MAX as u64));
    }

    #[test]
    fn test_validate_i64_input_absolute_min() {
        assert!(validate_i64_input_absolute(i64::MIN, "test", 5).is_ok());
        assert!(validate_i64_input_absolute(-5, "test", 5).is_ok());
        assert_eq!(
            validate_i64_input_absolute(-4, "test", 5)
                .unwrap_err()
                .to_string(),
            "test must be <= -5 or >= 5"
        );
        assert_eq!(
            validate_i64_input_absolute(4, "test", 5)
                .unwrap_err()
                .to_string(),
            "test must be <= -5 or >= 5"
        );
        assert!(validate_i64_input_absolute(5, "test", 5).is_ok());
    }

    #[test]
    fn test_validateargs_positional_and_dependencies() {
        let mut config = Config::new();
        assert!(validateargs(json!([]), &mut config).is_ok());
        assert!(validateargs(json!(["24"]), &mut config).is_err());

        config.forwards_limit = 10;
        assert!(validateargs(json!([]), &mut config).is_err());
        assert!(validateargs(json!({}), &mut config).is_err());
    }

    #[test]
    fn test_validate_exclude_states_empty_and_trailing_commas() {
        let empty = validate_exclude_states_input("").unwrap();
        assert!(empty.channel_states.is_empty());
        assert!(empty.channel_visibility.is_none());
        assert!(empty.connection_status.is_none());

        let whitespace = validate_exclude_states_input(" , ").unwrap();
        assert!(whitespace.channel_states.is_empty());
        assert!(whitespace.channel_visibility.is_none());
        assert!(whitespace.connection_status.is_none());

        let trailing = validate_exclude_states_input("ok, private,").unwrap();
        assert_eq!(trailing.channel_states.len(), 1);
        assert!(matches!(
            trailing.channel_visibility,
            Some(ChannelVisibility::Private)
        ));
        assert!(trailing.connection_status.is_none());

        assert!(validate_exclude_states_input("PUBLIC,PRIVATE").is_err());
        assert!(validate_exclude_states_input("ONLINE,OFFLINE").is_err());
        assert!(validate_exclude_states_input("NOT_A_STATE").is_err());
    }

    #[test]
    fn test_refresh_alias_overflow_rejected() {
        let mut config = Config::new();
        assert!(
            check_option(
                &mut config,
                Opt::RefreshAlias,
                &options::Value::Integer(i64::MAX),
            )
            .is_err()
        );
        assert!(check_option(&mut config, Opt::RefreshAlias, &options::Value::Integer(24)).is_ok());
    }
}
