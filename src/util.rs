use std::path::{Path, PathBuf};

use anyhow::anyhow;
use cln_plugin::{Error, Plugin};
use cln_rpc::{
    ClnRpc,
    model::{requests::ListnodesRequest, responses::ListpeerchannelsChannels},
    primitives::{ChannelState, PublicKey},
};
use fixed_decimal::{FixedInteger, Sign, UnsignedDecimal};
use icu_datetime::{DateTimeFormatter, fieldsets};
use icu_decimal::{DecimalFormatter, options::DecimalFormatterOptions};
use icu_locale::Locale;
use jiff::{Timestamp, tz::TimeZone};
use tabled::{
    Table,
    settings::{
        Modify,
        Width,
        object::{Columns, Object, Rows},
    },
};

use crate::structs::{Config, GraphCharset, NO_ALIAS_SET, NODE_GOSSIP_MISS, PluginState};

pub fn is_active_state(channel: &ListpeerchannelsChannels) -> bool {
    matches!(
        channel.state,
        ChannelState::OPENINGD
            | ChannelState::CHANNELD_AWAITING_LOCKIN
            | ChannelState::CHANNELD_NORMAL
            | ChannelState::DUALOPEND_OPEN_INIT
            | ChannelState::DUALOPEND_OPEN_COMMITTED
            | ChannelState::DUALOPEND_OPEN_COMMIT_READY
            | ChannelState::DUALOPEND_AWAITING_LOCKIN
            | ChannelState::CHANNELD_AWAITING_SPLICE
    )
}

pub fn make_channel_flags(private: bool, offline: bool, splicing: bool) -> String {
    let mut flags = String::from("[");
    if private {
        flags.push('P');
    } else {
        flags.push('_');
    }

    if offline {
        flags.push('O');
    } else {
        flags.push('_');
    }

    if splicing {
        flags.push('S');
    } else {
        flags.push('_');
    }
    flags.push(']');
    flags
}

#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::cast_sign_loss)]
#[allow(clippy::cast_precision_loss)]
pub fn draw_chans_graph(
    config: &Config,
    to_us_msat: u64,
    to_them_msat: u64,
    graph_max_chan_side_msat: u64,
) -> String {
    let draw_utf8 = GraphCharset::new_utf8();
    let draw_ascii = GraphCharset::new_ascii();

    let our_len = ((to_us_msat as f64 / graph_max_chan_side_msat as f64) * 23.0).round() as usize;
    let their_len =
        ((to_them_msat as f64 / graph_max_chan_side_msat as f64) * 23.0).round() as usize;

    let draw = if config.utf8 { &draw_utf8 } else { &draw_ascii };

    let mut mid = draw.mid.clone();
    let left;
    let right;

    if our_len == 0 {
        left = format!("{:>23}", "");
        mid.clone_from(&draw.double_left);
    } else {
        left = format!("{:>23}", draw.left.clone() + &draw.bar.repeat(our_len - 1));
    }

    if their_len == 0 {
        right = format!("{:23}", "");
        // Both 0 is a special case.
        if our_len == 0 {
            mid.clone_from(&draw.empty);
        } else {
            mid.clone_from(&draw.double_right);
        }
    } else {
        right = format!("{:23}", draw.bar.repeat(their_len - 1) + &draw.right);
    }

    format!("{left}{mid}{right}")
}

pub struct LocaleFormatters {
    locale: Locale,
    decimal: DecimalFormatter,
    datetime: Option<DateTimeFormatter<fieldsets::YMDT>>,
    last_ts: Option<(u64, String)>,
}

impl LocaleFormatters {
    pub fn new(locale: &Locale) -> Result<Self, Error> {
        let decimal =
            DecimalFormatter::try_new(locale.clone().into(), DecimalFormatterOptions::default())
                .map_err(|e| anyhow!("Could not create DecimalFormatter: locale invalid? {e}"))?;
        Ok(Self {
            locale: locale.clone(),
            decimal,
            datetime: None,
            last_ts: None,
        })
    }

    pub fn u64_to_btc_string(&self, amount_msat: u64) -> String {
        let mut fixed_decimal = UnsignedDecimal::from(amount_msat);
        fixed_decimal = fixed_decimal.multiplied_pow10(-11);
        fixed_decimal = fixed_decimal.trunced(-8);
        fixed_decimal = fixed_decimal.padded_end(-8);
        self.decimal
            .format(&fixed_decimal::Signed::new(Sign::None, fixed_decimal))
            .to_string()
    }

    pub fn u64_to_sat_string(&self, amount_sat: u64) -> String {
        let fixed_decimal = FixedInteger::from(amount_sat);
        self.decimal.format(&fixed_decimal.into()).to_string()
    }

    pub fn timestamp_to_localized_datetime_string(
        &mut self,
        timestamp: u64,
    ) -> Result<String, Error> {
        if let Some((cached_ts, ref cached_str)) = self.last_ts {
            if cached_ts == timestamp {
                return Ok(cached_str.clone());
            }
        }
        let formatter = match self.datetime {
            Some(ref fmt) => fmt,
            None => {
                let fmt = DateTimeFormatter::try_new(
                    self.locale.clone().into(),
                    fieldsets::YMDT::short(),
                )
                .map_err(|e| anyhow!("Could not create DateTimeFormatter: {e}"))?;
                self.datetime.insert(fmt)
            }
        };
        let secs =
            i64::try_from(timestamp).map_err(|_| anyhow!("Timestamp out of range: {timestamp}"))?;
        let datetime = Timestamp::from_second(secs)
            .map_err(|_| anyhow!("Timestamp out of range: {timestamp}"))?
            .to_zoned_datetime(TimeZone::system());
        let datetime_iso = icu_time::DateTime {
            date: icu_calendar::Date::try_new_gregorian(
                i32::from(datetime.year()),
                u8::try_from(datetime.month())?,
                u8::try_from(datetime.day())?,
            )?,
            time: icu_time::Time::try_new(
                u8::try_from(datetime.hour())?,
                u8::try_from(datetime.minute())?,
                u8::try_from(datetime.second())?,
                u32::try_from(datetime.subsec_nanosecond())?,
            )?,
        };
        let formatted = formatter.format(&datetime_iso).to_string();
        self.last_ts = Some((timestamp, formatted.clone()));
        Ok(formatted)
    }

    pub fn format_timestamp_or_error(&mut self, timestamp: u64) -> String {
        self.timestamp_to_localized_datetime_string(timestamp)
            .unwrap_or_else(|_| "ERROR".to_owned())
    }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0f) as usize]);
    }
    // SAFETY: `HEX` contains only ASCII bytes.
    String::from_utf8(out).unwrap()
}

#[inline]
pub fn is_printable_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

#[inline]
pub fn apply_cell_width_fast(mut s: String, max_len: i64, needs_tabled_width: &mut bool) -> String {
    if max_len < 0 {
        let abs_len = usize::try_from(max_len.unsigned_abs()).unwrap_or(usize::MAX);
        if s.len() > abs_len || !is_printable_ascii(&s) {
            *needs_tabled_width = true;
        }
        return s;
    }
    let max_len = usize::try_from(max_len).unwrap_or(usize::MAX);
    if is_printable_ascii(&s) {
        if s.len() > max_len {
            const SUFFIX: &str = "[..]";
            if max_len >= SUFFIX.len() {
                s.truncate(max_len - SUFFIX.len());
                s.push_str(SUFFIX);
            } else {
                s.clear();
                s.push_str(&SUFFIX[..max_len]);
            }
        }
    } else if s.len() > max_len || s.contains('\t') {
        *needs_tabled_width = true;
    }
    s
}

pub fn apply_column_width(
    table: &mut Table,
    col_idx: usize,
    max_len: i64,
    needs_tabled_width: bool,
) -> Result<(), Error> {
    if !needs_tabled_width {
        return Ok(());
    }
    if max_len < 0 {
        table.with(
            Modify::new(Columns::one(col_idx).not(Rows::first()))
                .with(Width::wrap(usize::try_from(max_len.unsigned_abs())?).keep_words(true)),
        );
    } else {
        table.with(
            Modify::new(Columns::one(col_idx).not(Rows::first()))
                .with(Width::truncate(usize::try_from(max_len)?).suffix("[..]")),
        );
    }
    Ok(())
}

pub async fn get_alias(
    rpc: &mut ClnRpc,
    plugin: &Plugin<PluginState>,
    peer_id: PublicKey,
) -> Result<String, Error> {
    let alias = plugin
        .state()
        .alias_map
        .lock()
        .get::<PublicKey>(&peer_id)
        .cloned();
    match alias {
        Some(a) => Ok(a),
        None => {
            if let Some(node) = rpc
                .call_typed(&ListnodesRequest { id: Some(peer_id) })
                .await?
                .nodes
                .first()
            {
                let new_alias = match &node.alias {
                    Some(newalias) => newalias,
                    None => NO_ALIAS_SET,
                };
                let features = node.features.as_deref().unwrap_or("");
                let feature_bits = match set_bits(features) {
                    Ok(f) => f,
                    Err(e) => {
                        log::info!("Error reading feature bits: {e}");
                        Vec::new()
                    }
                };
                plugin
                    .state()
                    .node_features
                    .lock()
                    .insert(peer_id, feature_bits);
                plugin
                    .state()
                    .alias_map
                    .lock()
                    .insert(peer_id, new_alias.to_owned());
                Ok(new_alias.to_owned())
            } else {
                let new_alias = NODE_GOSSIP_MISS;
                plugin
                    .state()
                    .node_features
                    .lock()
                    .insert(peer_id, Vec::new());
                plugin
                    .state()
                    .alias_map
                    .lock()
                    .insert(peer_id, new_alias.to_owned());
                Ok(new_alias.to_owned())
            }
        }
    }
}

#[allow(clippy::cast_precision_loss)]
#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::cast_sign_loss)]
pub fn feeppm_effective_from_amts(
    amount_msat_start: u64,
    amount_msat_end: u64,
) -> Result<u32, Error> {
    if amount_msat_end == 0 {
        return Err(anyhow!(
            "Forward out_msat is 0 (in_msat={amount_msat_start}), cannot compute effective fee ppm"
        ));
    }
    let fee_msat = amount_msat_start
        .checked_sub(amount_msat_end)
        .ok_or_else(|| {
            anyhow!(
                "Forward in_msat ({amount_msat_start}) is smaller than out_msat ({amount_msat_end})"
            )
        })?;
    let ppm = ((fee_msat as f64 / amount_msat_end as f64) * 1_000_000.0).ceil();
    if !ppm.is_finite() || ppm < 0.0 || ppm > f64::from(u32::MAX) {
        return Err(anyhow!(
            "Forward effective fee ppm overflows u32 (in_msat={amount_msat_start}, out_msat={amount_msat_end})"
        ));
    }
    Ok(ppm as u32)
}

pub fn replace_escaping_chars_owned(s: String) -> String {
    if s.bytes()
        .all(|b| (0x20..=0x7e).contains(&b) && b != b'"' && b != b'\\')
    {
        return s;
    }
    let mut result = String::with_capacity(s.len());

    for c in s.chars() {
        let replacement = match c {
            '"' => '\'',
            '\\' => '/',
            '\n' | '\t' | '\r' => ' ',
            _ if c.is_control() => '_',
            _ => c,
        };
        result.push(replacement);
    }

    result
}

#[macro_export]
macro_rules! impl_table_column {
    (
        $enum_name:ty,
        env_var = $env_var:expr_2021,
        exclude_default = [$($exclude:ident),+ $(,)?],
        numerical = [$($numerical:ident),* $(,)?],
        optional_numerical = [$($optional_numerical:ident),* $(,)?],
    ) => {
        impl $crate::structs::TableColumn for $enum_name {
            const NUMERICAL: &'static [Self] = &[$(Self::$numerical),*];
            const OPTIONAL_NUMERICAL: &'static [Self] = &[$(Self::$optional_numerical),*];

            fn default_columns() -> Vec<Self> {
                let mut all = <$enum_name as strum::IntoEnumIterator>::iter().collect::<Vec<_>>();
                all.retain(|c| {
                    !($(c == &Self::$exclude)||*)
                });
                all
            }

            fn parse_column(input: &str) -> Result<Self, Error> {
                Self::from_str(input).map_err(|_| {
                    anyhow!("`{}` not found in valid {} names!", input, $env_var)
                })
            }

            fn parse_columns(input: &str) -> Result<Vec<Self>, Error> {
                let cleaned: String = input.chars().filter(|c| !c.is_whitespace()).collect();
                let parts: Vec<&str> = cleaned.split(',').filter(|s| !s.is_empty()).collect();

                if parts.is_empty() {
                    return Err(anyhow::anyhow!(
                        "{} must contain at least one column!",
                        $env_var
                    ));
                }

                let mut seen = std::collections::HashSet::new();
                let mut parsed = Vec::with_capacity(parts.len());
                for &part in &parts {
                    let col = Self::parse_column(part)?;
                    if !seen.insert(col) {
                        return Err(anyhow::anyhow!(
                            "Duplicate entry detected in {}: {}",
                            $env_var, part
                        ));
                    }
                    parsed.push(col);
                }

                Ok(parsed)
            }

            // fn all_list_string() -> String {
            //     use strum::IntoEnumIterator;
            //     <$enum_name as IntoEnumIterator>::iter()
            //         .map(|c| c.to_string())
            //         .collect::<Vec<String>>()
            //         .join(",")
            // }

            fn to_list_string(columns: &[Self]) -> String {
                columns.iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<String>>()
                    .join(",")
            }
        }
    };
}

#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::cast_sign_loss)]
#[inline]
pub const fn f64_to_u64_trunc(f: f64) -> u64 {
    f as u64
}

#[allow(clippy::cast_precision_loss)]
#[inline]
pub const fn perc_trunc_u64(dividend: u64, divisor: u64) -> Option<f64> {
    if divisor == 0 {
        return None;
    }
    Some((dividend as f64 / divisor as f64) * 100.0)
}

#[inline]
pub const fn rounded_div_u64(dividend: u64, divisor: u64) -> u64 {
    let quotient = dividend / divisor;
    let remainder = dividend % divisor;
    quotient + (remainder << 1 >= divisor) as u64
}

#[inline]
pub fn accumulate_msat(slot: &mut Option<u64>, value: u64) -> Result<(), Error> {
    if let Some(existing) = slot {
        *existing = existing
            .checked_add(value)
            .ok_or_else(|| anyhow!("msat total overflow: {existing} + {value}"))?;
    } else {
        *slot = Some(value);
    }
    Ok(())
}

pub fn set_bits(hex: &str) -> Result<Vec<u16>, Error> {
    let mut result = Vec::new();

    for (i, hex_char) in hex.chars().rev().enumerate() {
        let value = hex_char
            .to_digit(16)
            .ok_or_else(|| anyhow!("Invalid hexadecimal character: {hex_char}"))?;

        for bit in 0..4 {
            if (value >> bit) & 1 == 1 {
                result.push(u16::try_from(i * 4 + bit)?);
            }
        }
    }

    Ok(result)
}

#[test]
fn test_flags() {
    assert_eq!(make_channel_flags(false, false, true), "[__S]");
    assert_eq!(make_channel_flags(true, false, true), "[P_S]");
    assert_eq!(make_channel_flags(false, true, true), "[_OS]");
    assert_eq!(make_channel_flags(true, true, true), "[POS]");
    assert_eq!(make_channel_flags(false, false, false), "[___]");
    assert_eq!(make_channel_flags(true, false, false), "[P__]");
    assert_eq!(make_channel_flags(false, true, false), "[_O_]");
    assert_eq!(make_channel_flags(true, true, false), "[PO_]");
}

#[test]
fn test_set_bits() {
    assert_eq!(set_bits("0").unwrap(), Vec::<u16>::new());
    assert_eq!(set_bits("1").unwrap(), vec![0]);
    assert_eq!(set_bits("3").unwrap(), vec![0, 1]);
    assert_eq!(set_bits("F").unwrap(), vec![0, 1, 2, 3]);
}

#[test]
fn test_timestamp_non_gregorian_locales() {
    use std::str::FromStr;

    for loc in ["en-US", "th-TH", "fa-IR", "ar-SA", "ja-JP-u-ca-japanese"] {
        let locale = icu_locale::Locale::from_str(loc).unwrap();
        let mut fmts = LocaleFormatters::new(&locale).unwrap();
        let formatted = fmts
            .timestamp_to_localized_datetime_string(1_700_000_000)
            .unwrap();
        assert!(!formatted.is_empty(), "empty output for locale {loc}");
        // Verify 1-entry cache returns identical result
        let cached = fmts
            .timestamp_to_localized_datetime_string(1_700_000_000)
            .unwrap();
        assert_eq!(formatted, cached);
    }
}

#[test]
fn test_apply_cell_width_matches_tabled() {
    use tabled::{builder::Builder, grid::records::vec_records::Text, settings::Style};

    for max_len in [0_i64, 1, 2, 3, 4, 5, 8, 20] {
        for input in ["", "a", "abcd", "abcde", "hello world 1234567890"] {
            let mut needs_tabled = false;
            let fast = apply_cell_width_fast(input.to_owned(), max_len, &mut needs_tabled);
            assert!(!needs_tabled);

            let mut t_fast =
                Builder::from_vec(vec![vec![Text::new("H".to_owned())], vec![Text::new(fast)]])
                    .build();
            t_fast.with(Style::empty());

            let mut t_ref = Builder::from_vec(vec![
                vec![Text::new("H".to_owned())],
                vec![Text::new(input.to_owned())],
            ])
            .build();
            t_ref.with(Style::empty());
            t_ref.with(
                Modify::new(Columns::one(0).not(Rows::first()))
                    .with(Width::truncate(usize::try_from(max_len).unwrap()).suffix("[..]")),
            );
            assert_eq!(
                t_fast.to_string(),
                t_ref.to_string(),
                "mismatch for max_len={max_len} input={input:?}"
            );
        }
    }
}

pub fn make_rpc_path(plugin: &Plugin<PluginState>) -> PathBuf {
    Path::new(&plugin.configuration().lightning_dir).join(plugin.configuration().rpc_file)
}

pub trait CutoffProbe {
    fn probe_first(
        &mut self,
        start: u64,
    ) -> impl std::future::Future<Output = Result<Option<(u64, Option<u64>)>, Error>>;
}

/// Locate the earliest `updated_index < tail_start` whose entry is near or at
/// `cutoff_timestamp`, skipping arbitrary non-matching gaps via exponential
/// backward probing + binary search (`limit = 1`).
pub async fn find_cutoff_index<P: CutoffProbe>(
    probe: &mut P,
    tail_start: u64,
    cutoff_timestamp: u64,
    page_size: u64,
    rpc_calls: &mut usize,
) -> Result<Option<u64>, Error> {
    let mut hi_in = tail_start;
    let mut earliest_in_window: Option<u64> = None;
    let mut step: u64 = page_size * 2;
    let mut probe_base = tail_start;

    let mut lo_old = loop {
        let probe_idx = probe_base.saturating_sub(step).max(1);
        *rpc_calls += 1;
        let first = probe.probe_first(probe_idx).await?;

        match first {
            None => {
                hi_in = probe_idx;
                if probe_idx == 1 {
                    return Ok(earliest_in_window);
                }
                probe_base = probe_idx;
                step = step.saturating_mul(2);
            }
            Some((idx, _)) if idx >= hi_in => {
                hi_in = probe_idx;
                if probe_idx == 1 {
                    return Ok(earliest_in_window);
                }
                probe_base = probe_idx;
                step = step.saturating_mul(2);
            }
            Some((idx, Some(ts))) if ts < cutoff_timestamp => {
                break idx;
            }
            Some((idx, _)) => {
                earliest_in_window = Some(idx);
                hi_in = idx;
                if probe_idx == 1 {
                    return Ok(earliest_in_window);
                }
                probe_base = probe_idx;
                step = step.saturating_mul(2);
            }
        }
    };

    while hi_in.saturating_sub(lo_old) > page_size {
        let mid = lo_old + (hi_in - lo_old) / 2;
        *rpc_calls += 1;
        let first = probe.probe_first(mid).await?;

        match first {
            None => hi_in = mid,
            Some((idx, _)) if idx >= hi_in => hi_in = mid,
            Some((idx, Some(ts))) if ts < cutoff_timestamp => lo_old = idx,
            Some((idx, _)) => hi_in = idx,
        }
    }

    Ok(Some(lo_old + 1))
}

#[cfg(test)]
mod cutoff_tests {
    use super::*;

    struct MockProbe {
        entries: Vec<(u64, Option<u64>)>,
    }

    impl CutoffProbe for MockProbe {
        async fn probe_first(&mut self, start: u64) -> Result<Option<(u64, Option<u64>)>, Error> {
            Ok(self.entries.iter().copied().find(|(idx, _)| *idx >= start))
        }
    }

    #[test]
    fn test_find_cutoff_index_preserves_earliest_in_window_without_old_entries() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            // Regression: earliest in-window entry is at 9500 (< tail_start=10000),
            // with no older entries before it. Subsequent backward probes return 9500 >= hi_in
            // and previously returned Ok(None), dropping [9500..10000).
            let mut probe = MockProbe {
                entries: vec![(9500, Some(600)), (9800, Some(650)), (10050, Some(700))],
            };
            let mut calls = 0;
            let res = find_cutoff_index(&mut probe, 10_000, 500, 1000, &mut calls)
                .await
                .unwrap();
            assert_eq!(res, Some(9500));

            // Gap between earliest in-window entry (4500) and tail_start (10000).
            let mut probe = MockProbe {
                entries: vec![(4500, Some(600)), (10050, Some(700))],
            };
            let mut calls = 0;
            let res = find_cutoff_index(&mut probe, 10_000, 500, 1000, &mut calls)
                .await
                .unwrap();
            assert_eq!(res, Some(4500));

            // No entries before tail_start at all.
            let mut probe = MockProbe {
                entries: vec![(10050, Some(700))],
            };
            let mut calls = 0;
            let res = find_cutoff_index(&mut probe, 10_000, 500, 1000, &mut calls)
                .await
                .unwrap();
            assert_eq!(res, None);

            // Mixed old and in-window entries with large gaps.
            let mut probe = MockProbe {
                entries: vec![
                    (100, Some(400)),
                    (2500, Some(450)),
                    (3000, Some(500)),
                    (9500, Some(600)),
                ],
            };
            let mut calls = 0;
            let res = find_cutoff_index(&mut probe, 10_000, 500, 1000, &mut calls)
                .await
                .unwrap();
            let start = res.unwrap();
            assert!(start > 2500 && start <= 3000, "unexpected start={start}");
        });
    }
}

pub fn format_host_port(host: &str, port: u16) -> String {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

pub fn malformed_entries_footer(count: u64) -> String {
    format!(
        "\nSkipped {count} malformed {}. Check logs for details.",
        if count == 1 { "entry" } else { "entries" }
    )
}

#[test]
fn test_malformed_entries_footer() {
    assert_eq!(
        malformed_entries_footer(1),
        "\nSkipped 1 malformed entry. Check logs for details."
    );
    assert_eq!(
        malformed_entries_footer(3),
        "\nSkipped 3 malformed entries. Check logs for details."
    );
}

pub fn cutoff_timestamp_from_hours(now_utc: u64, hours: u64, opt_name: &str) -> Result<u64, Error> {
    let secs = hours
        .checked_mul(60 * 60)
        .ok_or_else(|| anyhow!("{opt_name} overflow: `{hours}` hours overflows seconds"))?;
    now_utc.checked_sub(secs).ok_or_else(|| {
        anyhow!("{opt_name} (`{hours}` hours) exceeds current Unix timestamp ({now_utc}s)")
    })
}

pub fn current_cutoff_timestamp(hours: u64, opt_name: &str) -> Result<u64, Error> {
    let now_utc = u64::try_from(Timestamp::now().as_second())
        .map_err(|_| anyhow!("System clock is before Unix epoch"))?;
    cutoff_timestamp_from_hours(now_utc, hours, opt_name)
}

#[test]
fn test_cutoff_timestamp_from_hours() {
    assert_eq!(
        cutoff_timestamp_from_hours(10_000, 1, "summars-forwards").unwrap(),
        6_400
    );
    assert!(cutoff_timestamp_from_hours(1_000, 1, "summars-forwards").is_err());
    assert!(cutoff_timestamp_from_hours(10_000, u64::MAX, "summars-forwards").is_err());
}

#[test]
fn test_feeppm_and_timestamp_edge_cases() {
    use std::str::FromStr;

    assert_eq!(feeppm_effective_from_amts(10_005, 10_000).unwrap(), 500);
    assert_eq!(feeppm_effective_from_amts(10_000, 10_000).unwrap(), 0);
    assert!(feeppm_effective_from_amts(10_000, 0).is_err());
    assert!(feeppm_effective_from_amts(9_000, 10_000).is_err());
    assert!(feeppm_effective_from_amts(u64::MAX, 1).is_err());

    let mut total = None;
    accumulate_msat(&mut total, 1_000).unwrap();
    accumulate_msat(&mut total, 2_500).unwrap();
    assert_eq!(total, Some(3_500));
    assert!(accumulate_msat(&mut total, u64::MAX).is_err());
    assert_eq!(total, Some(3_500));

    let locale = icu_locale::Locale::from_str("en-US").unwrap();
    let mut fmts = LocaleFormatters::new(&locale).unwrap();
    assert!(
        fmts.timestamp_to_localized_datetime_string(u64::MAX)
            .is_err()
    );
    assert_eq!(fmts.format_timestamp_or_error(u64::MAX), "ERROR");
}

#[test]
fn test_perc_trunc_u64_zero_divisor() {
    assert_eq!(perc_trunc_u64(0, 0), None);
    assert_eq!(perc_trunc_u64(100, 0), None);
    assert!((perc_trunc_u64(1, 4).unwrap() - 25.0).abs() < 1e-12);
}
#[test]
fn test_format_host_port() {
    assert_eq!(format_host_port("127.0.0.1", 9735), "127.0.0.1:9735");
    assert_eq!(format_host_port("::1", 9292), "[::1]:9292");
    assert_eq!(format_host_port("2001:db8::1", 9735), "[2001:db8::1]:9735");
    assert_eq!(format_host_port("[::1]", 9292), "[::1]:9292");
    assert_eq!(
        format_host_port("example.onion", 9735),
        "example.onion:9735"
    );
}
