<table border="0">
  <tr>
    <td>
      <a href="https://github.com/daywalker90/summars/actions/workflows/latest_v26.06.yml">
        <img src="https://github.com/daywalker90/summars/actions/workflows/latest_v26.06.yml/badge.svg?branch=master">
      </a>
    </td>
    <td>
      <a href="https://github.com/daywalker90/summars/actions/workflows/master_v26.06.yml">
        <img src="https://github.com/daywalker90/summars/actions/workflows/master_v26.06.yml/badge.svg?branch=master">
      </a>
    </td>
  </tr>
  <tr>
    <td>
      <a href="https://github.com/daywalker90/summars/actions/workflows/latest_v26.12.yml">
        <img src="https://github.com/daywalker90/summars/actions/workflows/latest_v26.12.yml/badge.svg?branch=master">
      </a>
    </td>
    <td>
      <a href="https://github.com/daywalker90/summars/actions/workflows/master_v26.12.yml">
        <img src="https://github.com/daywalker90/summars/actions/workflows/master_v26.12.yml/badge.svg?branch=master">
      </a>
    </td>
  </tr>
</table>

# summars
`summars` is a Core Lightning plugin that shows a summary of your channels. It can also show closed channels, recent forwards, payments, and paid invoices.

* [Installation](#installation)
* [Building](#building)
* [Methods](#methods)
* [Example Usage](#example-usage)
* [Supported plugins](#supported-plugins)
* [How to set options](#how-to-set-options)
* [Options](#options)
* [Availability Database](#availability-database)
* [Thanks](#thanks)

# Installation
Supported Core Lightning versions: `v26.06` and `v26.12` (see the CI badges above).

For general instructions on how to install plugins, see the plugins repository [README.md](https://github.com/lightningd/plugins/blob/master/README.md#Installation).

Download release binaries and find more information on the [release](https://github.com/daywalker90/summars/releases) page. Available targets:
* `x86_64-linux`
* `armv7-linux` (Raspberry Pi 32-bit)
* `aarch64-linux` (Raspberry Pi 64-bit)
* `universal-apple-darwin` (macOS)

On Linux, run `uname -m` to check your architecture.

# Building
You can build the plugin yourself instead of using the release binaries.
First, clone the repository:

```
git clone https://github.com/daywalker90/summars.git
```

Install Rust compiler version 1.85 or later. We recommend [rustup](https://rustup.rs/).

Build with [Supported plugins](#supported-plugins):

```
cd summars
cargo build --release
```

Build without [Supported plugins](#supported-plugins):

```
cd summars
cargo build --no-default-features --release
```

Find the built binary at `target/release/summars`.

Note: The release build uses the `optimized` profile and includes [Supported plugins](#supported-plugins).

# Methods

`summars` provides two RPC commands:
* `summars`: Shows the channel summary and optional tables.
* `summars-refreshalias`: Refreshes the peer alias cache manually.

# Example Usage

```
lightning-cli summars summars-forwards=200 summars-pays=3 summars-invoices=3
address=03da2efc78ba5420048e636e541e3b484d3e314e2fca7672c0450214f7a9f2fd2e@189.78.23.211:9735
num_utxos=11
utxo_amount=0.12589003 BTC
num_channels=13
num_connected=12
num_gossipers=2
avail_out=0.05529782 BTC
avail_in=0.09208059 BTC
fees_collected=0.00001555 BTC
channels_flags=P:private O:offline S:spliceable
 OUT_SATS  |  IN_SATS   |     SCID      |  MAX_HTLC  | FLAG  | BASE |  PPM  |        ALIAS         |                              PEER_ID                               | UPTIME | HTLCS |  STATE
-----------+------------+---------------+------------+-------+------+-------+----------------------+--------------------------------------------------------------------+--------+-------+---------
   103,313 |     96,686 | 2471854x37x7  |     51,000 | [__S] |    0 |     1 | node204.fra.memp[..] | 039c14fdec2d958e3d14cebf657451bbd9e039196615785e82c917f274e3fb2205 |   100% |     0 |   OK
    84,313 |    115,686 | 2471854x37x9  |     51,000 | [_O_] |    0 |     1 | node205.fra.memp[..] | 033589bbcb233ffc416cefd5437c7f37e9d7cb7942d405e39e72c4c846d9b37f18 |    81% |     0 | ONCHAIN
   172,977 |     27,022 | 2471854x37x10 |     51,000 | [___] |    0 |     1 | OLYMPUS by ZEUS      | 03e84a109cd70e57864274932fc87c5e6434c59ebb8e6e7d28532219ba38f7f6df |   100% |     0 |   OK
   194,978 |      5,021 | 2471854x37x12 |     51,000 | [___] |    0 |     1 | 1ML.com node ALPHA   | 02312627fdf07fbdd7e5ddb136611bdde9b00d26821d14d94891395452f67af248 |   100% |     0 |   OK
    10,147 |    189,852 | 2471854x37x13 |          1 | [P__] |    0 |     1 | cyclopes             | 028ec70462207b57e3d4d9332d9e0aee676c92d89b7c9fb0850fc2a24814d4d83c |   100% |     0 |   OK
    13,947 |    186,052 | 2471854x37x14 |          1 | [___] |    0 |     1 | 030f375d8aecdddc8523 | 030f375d8aecdddc852309c15c3b67c2934de0de4d31e1e04a03d656ca0a78d008 |   100% |     0 |   OK
   127,035 |    873,964 | 2476625x46x0  |     51,000 | [___] |    0 | 1,849 | lndus1.next.zaphq.io | 022251a9fa007cd60acee9cbc6ab4b15d2ad52cad5f271b0276d3b2d97e3d87b43 |    87% |     0 |   OK
    48,836 |    952,163 | 2476625x46x1  |          1 | [___] |    0 | 1,849 | lndus0.next.zaphq.io | 028c3640c57ffe47eb41db8225968833c5032f297aeba98672d6f7037090d59e3f |    86% |     0 |   OK
   380,431 |    620,568 | 2476625x46x2  |     51,000 | [___] |    0 |     1 | Bitnob(Jos, 2001)    | 035c32eded21dd4a073153c4e3c1e56618f1f77b8edb66653a0a643f7a78260117 |    99% |     0 |   OK
   375,512 |    625,487 | 2476625x46x3  |    990,990 | [___] |    0 |     1 | lndus0.dev.zaphq.io  | 03819f6e407d3890484bed25b56b2ca582a883a4aa5671965462f591732381b358 |   100% |     0 |   OK
   253,922 |    747,077 | 2476625x46x4  |    990,990 | [___] |    0 |     1 | lndus1.dev.zaphq.io  | 02be8f360e57600486b93dd33ea0872a4e14a259924ba4084f27d693a77d151158 |   100% |     0 |   OK
    26,738 |  1,819,119 | 2476654x19x0  |          1 | [__S] |    0 |     1 | Boltz                | 03f060953bef5b777dc77e44afa3859d022fc1a77c55138deb232ad7255e869c00 |   100% |     0 |   OK
    49,714 |    951,285 | 2501790x6x4   |          1 | [___] |    0 |     1 | endurance            | 03933884aaf1d6b108397e5efe5c86bcf2d8ca8d2f700eda99db9214fc2712b134 |   100% |     0 |   OK


forwards (last 200h, limit: off):
 resolved_time         in_alias               out_alias             in_sats   out_sats   fee_msats
 5/16/24, 3:48:58 PM   lndus1.next.zaphq.io   02758997f184be06f435    11,503     11,503          11

 Total of 1 forwards in the last 200h: 11,503 in_sats 11,503 out_sats 0 fee_sats


pays (last 3h, limit: off):
 completed_at          payment_hash                                                       sats_sent   fee_sats   destination
 5/19/24, 5:34:58 PM   19483c34259aa832a6bb805b72bc02db89d639975608adf4371d8ff4eda8be99      50,000          0   Boltz
 5/19/24, 5:34:59 PM   175168a906829f668d712786604bc1db04358f02fcf37563afb58402a7cb9282      50,000          0   Boltz
 5/19/24, 5:35:01 PM   ad6491728f6a120980f14a5eb5688b7406ec2563525af812b911a39649da3f09      50,000          0   Boltz
 5/19/24, 5:35:02 PM   d2ca9282a0a546b01b6ff5ecc71a313cbe0c2f0ac084b9075c203078f8dbaa71      50,000          0   Boltz
 5/19/24, 5:35:03 PM   71ce7cabc80f55b51dd9373f2ea57acaa21b9087e993ebfad3b4302dc46a943b      50,000          0   Boltz
 5/19/24, 5:35:04 PM   cbd929f8a0bc4bc46dba51b0dc3188662708d1bd8e6ae5ee71ccd894194d40db      50,000          0   Boltz

 Total of 6 pays in the last 3h: 300,000 sats_requested 300,000 sats_sent 0 fee_sats


invoices (last 3h, limit: off):
 paid_at               label                            sats_received   payment_hash
 5/19/24, 5:35:21 PM   WpcvbXKW                                50,000   39eb0fa161fb85ab7c653bdfb49da8ca4914287b2ecd567968a3c4156c285768
 5/19/24, 5:35:22 PM   TQCankEM                                50,000   432c37e7bfae40df087e2e8a3c4590d3cd7011ebf56760dee8edfea3b8281e0e
 5/19/24, 5:35:23 PM   HgGRjkrs                                50,000   3568ebd9431ec2cf17528ba4e7a144aca62f9606f7766a33afd41ef30c50700c
 5/19/24, 5:35:25 PM   82ac9e392f2dd41f4d53ff9ebe[..]          50,000   623743a48f5d0a8f20b9605228b4da0be7bd2cd72f7da39ec0028bf953317785
 5/19/24, 5:35:26 PM   82ac9e392f2dd41f4d53ff9ebe[..]          50,000   be5fe3a6fff1efe77362186f357414f69d6d43e26f35af6233135fb2fcac06e3
 5/19/24, 5:35:27 PM   82ac9e392f2dd41f4d53ff9ebe[..]          50,000   7ad2e0bb16ecc6f3f893c9f626cdb85802aa27c0ff00d24bce32e28dbebb32ab

 Total of 6 invoices in the last 3h: 300,000 sats_received
```


```
lightning-cli summars summars-columns=GRAPH_SATS,SCID summars-style=empty summars-sort-by=IN_SATS
address=03da2efc781a5420088e636e342e3b484d3e514e1fca7672c0450515f7a9f2fd6e@129.38.53.21:9735
num_utxos=5
utxo_amount=0.25046909 BTC
num_channels=5
num_connected=5
num_gossipers=1
avail_out=0.15614095 BTC
avail_in=0.49208059 BTC
fees_collected=0.00103555 BTC
channels_flags=P:private O:offline S:spliceable
 ├0.16777060   OUT GRAPH_SATS IN     0.16777060┤      SCID
                        ╟─┤                       2472654x19x0
            ├───────────┼──────────┤              2534335x3x0
              ├─────────┼────────────┤            2536331x16x0
                   ├────┼─────────────────┤       2531339x15x0
                        ╟──────────────────────┤  2576452x228x0
```

# Supported plugins
- `summars` supports [hold](https://github.com/BoltzExchange/hold) `v0.3.3+`. The invoices table shows paid `hold` invoices like normal CLN invoices, with the label `holdinvoice`. `summars` fetches these invoices from the `hold` gRPC server. Performance note: `summars` scans `hold` invoices from ID 1 and saves the earliest index for your invoices time window. `summars` also tracks the earliest `accepted` or `unpaid` invoice, because a payer can still pay it later. If a very old `accepted` or `unpaid` invoice exists, `summars` must start from that index on every call. For best performance, make sure every `hold` invoice resolves to `paid` or `cancelled` quickly.

# How to set options
`summars` is a dynamic plugin with dynamic options. You can start it while CLN is running and change its options at runtime. You can set options in three ways:

1. Pass named `key=value` arguments to the `summars` command. Do not use positional arguments. These options apply only to that single `summars` call. You cannot set background task options here (`summars-refresh-alias`, `summars-availability-interval`, `summars-availability-window`).

* Example: `lightning-cli summars summars-forwards=6`

2. Pass options when you start the plugin dynamically.

* Example: `lightning-cli -k plugin subcommand=start plugin=/path/to/summars summars-forwards=6`

3. Save options permanently in the CLN config file. :warning: To change options while CLN is running, use [setconfig](https://docs.corelightning.org/reference/lightning-setconfig) instead of editing the config file manually. :warning: If your config file contains `summars` options, make sure CLN starts `summars` automatically. Add `plugin=/path/to/summars` to the config file or add a symlink to `summars` in your `plugins` directory. CLN refuses to start if the config file has options for an unloaded plugin. :warning: Do not edit the config file manually while CLN is running. If line numbers change, CLN crashes when you run [setconfig](https://docs.corelightning.org/reference/lightning-setconfig).

* Example: `lightning-cli setconfig summars-forwards 6`

You can mix these methods. If you set the same option with more than one method, `summars` uses the most recent value.

# Options
### Channels table
* `summars-columns` Comma-separated list of enabled columns in the channels table. This list also sets the column order. Valid columns: `GRAPH_SATS`, `PERC_US`, `OUT_SATS`, `IN_SATS`, `TOTAL_SATS`, `SCID`, `MIN_HTLC`, `MAX_HTLC`, `FLAG`, `BASE`, `IN_BASE`, `PPM`, `IN_PPM`, `ALIAS`, `PEER_ID`, `UPTIME`, `HTLCS`, `STATE`, `PING`. Default: `OUT_SATS`, `IN_SATS`, `SCID`, `MAX_HTLC`, `FLAG`, `BASE`, `PPM`, `ALIAS`, `PEER_ID`, `UPTIME`, `HTLCS`, `STATE`.
* `summars-sort-by` Sort the channels table by column name. Add `-` before the column name to reverse the sort order. Valid values: all `summars-columns` values except `GRAPH_SATS` (use `IN_SATS`, `OUT_SATS`, or `TOTAL_SATS` instead). Default: `SCID`.
* `summars-exclude-states` Comma-separated list of channel states to exclude from the channels table. Pass an empty string to clear exclusions. Valid states: `OPENING`, `AWAIT_LOCK`, `OK`, `SHUTTING_DOWN`, `CLOSINGD_SIGEX`, `CLOSINGD_DONE`, `AWAIT_UNILATERAL`, `FUNDING_SPEND`, `ONCHAIN`, `DUAL_OPEN`, `DUAL_COMMITTED`, `DUAL_COMMIT_RDY`, `DUAL_AWAIT`, `AWAIT_SPLICE`, `CLOSED`. Use `PUBLIC` or `PRIVATE` (not both) to filter by network visibility. Use `ONLINE` or `OFFLINE` (not both) to filter by connection status.
### Closed channels table
* `summars-closed-channels` Show the last `x` closed channels. `summars` sorts them by `last_stable_connection`, which may differ from the on-chain close time. Default: `0` (disabled).
* `summars-closed-channels-columns` Comma-separated list of enabled columns in the closed channels table. This list also sets the column order. Valid columns: `LAST_CONNECT`, `OUT_SATS`, `IN_SATS`, `TOTAL_SATS`, `SCID`, `PRIVATE`, `ALIAS`, `PEER_ID`, `HTLCS_SENT`, `CLOSE_CAUSE`. Default: `LAST_CONNECT`, `OUT_SATS`, `IN_SATS`, `SCID`, `PRIVATE`, `ALIAS`, `PEER_ID`, `HTLCS_SENT`, `CLOSE_CAUSE`.
### Forwards table
* `summars-forwards` Show successful forwards from the last `x` hours. Default: `0` hours (disabled).
* `summars-forwards-limit` Limit the number of entries that `summars-forwards` shows. Default: `0` (off).
* `summars-forwards-columns` Comma-separated list of enabled columns in the forwards table. This list also sets the column order. Valid columns: `received_time`, `resolved_time`, `in_channel`, `out_channel`, `in_alias`, `out_alias`, `in_sats`, `in_msats`, `out_sats`, `out_msats`, `fee_sats`, `fee_msats`, `eff_fee_ppm`. Default: `resolved_time`, `in_alias`, `out_alias`, `in_sats`, `out_sats`, `fee_msats`.
* `summars-forwards-filter-amount-msat` Filter out forwards with an **in** amount less than or equal to `x` msat. Show a summary of those forwards instead. Default: `-1` (disabled).
* `summars-forwards-filter-fee-msat` Filter out forwards with a **fee** amount less than or equal to `x` msat. Show a summary of those forwards instead. Default: `-1` (disabled).
### Pays table
* `summars-pays` Show successful payments from the last `x` hours. Default: `0` hours (disabled).
* `summars-pays-limit` Limit the number of entries that `summars-pays` shows. Default: `0` (off).
* `summars-pays-columns` Comma-separated list of enabled columns in the pays table. This list also sets the column order. Valid columns: `completed_at`, `payment_hash`, `sats_requested`, `msats_requested`, `sats_sent`, `msats_sent`, `fee_sats`, `fee_msats`, `destination`, `description`, `preimage`. Default: `completed_at`, `payment_hash`, `sats_sent`, `fee_sats`, `destination`. :warning: When you enable `description`, `summars` decodes BOLT11 descriptions locally. BOLT12 payments without a stored description need one extra `decode` RPC call for each shown payment. This can slow down `summars` if your time window has many BOLT12 payments.
### Invoices table
* `summars-invoices` Show paid invoices from the last `x` hours. Default: `0` hours (disabled).
* `summars-invoices-limit` Limit the number of entries that `summars-invoices` shows. Default: `0` (off).
* `summars-invoices-columns` Comma-separated list of enabled columns in the invoices table. This list also sets the column order. Valid columns: `paid_at`, `label`, `description`, `sats_received`, `msats_received`, `payment_hash`, `preimage`. Default: `paid_at`, `label`, `sats_received`, `payment_hash`.
* `summars-invoices-filter-amount-msat` Filter out invoices with a **received** amount less than or equal to `x` msat. Show a summary of those invoices instead. Default: `-1` (disabled).
### Background tasks
* `summars-refresh-alias` Hours between refreshes of node aliases in memory. Minimum: `1`. Default: `24` hours.
* `summars-availability-interval` Seconds between availability calculations. Minimum: `1`. Default: `300` seconds.
* `summars-availability-window` Time window in hours to average availability. Minimum: `1`. Default: `72` hours.
### Formatting
* `summars-locale` Set the locale for number and date formatting. Default: the system locale, or `en-US` if detection fails.
* `summars-utf8` Enable or disable UTF-8 characters in node aliases and `GRAPH_SATS`. When disabled, `summars` replaces non-ASCII characters in aliases with `?` and draws `GRAPH_SATS` in ASCII. Default: `true` (on).
* `summars-style` Set the table style for the channels and closed channels tables. Valid values: `ascii`, `modern`, `sharp`, `rounded`, `extended`, `psql`, `markdown`, `re_structured_text`, `dots`, `ascii_rounded`, `blank`, `empty`. See style previews at [tabled-styles](https://github.com/zhiburt/tabled/?tab=readme-ov-file#styles). Default: `psql`.
* `summars-flow-style` Set the table style for the flow tables (forwards, pays, and invoices). This option accepts the same valid values as `summars-style`. Default: `blank`.
* `summars-max-alias-length` Maximum length of an alias or payment destination before truncation. Must be `<= -5` or `>= 5`. Use a negative value (for example, `-20`) to wrap text at that length instead. Default: `20`.
* `summars-max-description-length` Maximum length of a description before truncation. Must be `<= -5` or `>= 5`. Use a negative value (for example, `-30`) to wrap text at that length instead. Default: `30`.
* `summars-max-label-length` Maximum length of an invoice label before truncation. Must be `<= -5` or `>= 5`. Use a negative value (for example, `-30`) to wrap text at that length instead. Default: `30`.
### Misc
* `summars-json` Return output in JSON format. Default: `false`.

# Availability Database
`summars` keeps availability data across plugin restarts.
`summars` stores the database in the `summars` directory inside your lightning directory (for example, `.lightning/bitcoin/summars/availdb.json`).
To reset this data, stop the plugin and delete the file.

# Thanks
Thanks to [cdecker](https://github.com/cdecker) for helping me write a plugin with `cln-plugin`. Thanks also to the community in https://t.me/lightningd and the authors of the original [summary](https://github.com/lightningd/plugins/tree/master/summary) plugin.
