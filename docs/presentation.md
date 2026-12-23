# How a value is shown: format, display_type, hidden, geo

A semantic model carries four properties no plan reads: `format`,
`display_type`, `hidden` and `geo`. They are for the application in front
of the engine. A client formats a value first, then renders the formatted
text by its display type, leaves a hidden column out of what it shows, and
puts a place on a map by its geo. The engine checks all four where they
are written, keeps each in one shape, and sends them out with every result
column. It never applies one:
rows come back raw in JSON, NDJSON and CSV, as the warehouse returned them.

`crates/semantic/src/presentation.rs` holds the rules, and the loader,
the spec and the planner all call it.

## Where they are written

**On a field**, in the model's YAML. That is the default for every query
that projects the field.

```yaml
- type: measure
  name: Revenue
  data_type: decimal
  format: currency:2
- type: dimension
  name: Account Name
  data_type: string
  display_type: { type: link, href: "https://crm.example.com/{{value}}" }
- type: dimension
  name: Account Id
  data_type: integer
  hidden: true
```

**On a projection**, in the spec. That overrides the field's for one
query, and it is the only place a calculation, which has no field, gets a
format:

```json
{ "projections": [
  { "field": "Account Id", "hidden": true },
  { "field": "Account Name",
    "display_type": { "type": "link", "href": "https://crm.example.com/accounts/{{Account Id}}" } },
  { "field": "Revenue", "format": "raw" },
  { "calculation": true, "alias": "Margin", "sql": "...", "format": "percent:1" }
] }
```

The order is the projection's own, then what a decorator makes of the
value, then the field's. On a projection, `format: raw` clears the
field's format, `display_type: none` clears its display type, and
`display_type: default` or a null says nothing and keeps the field's.
Strata echoes `default` back on every projection, which is why it means
"keep".

`hidden` on a field leaves it out of `fields` listings and search, and the
planner still plans it. `hidden` on a projection marks the column as
carried but not shown, as a column another column's template reads is.
The two are separate: a hidden field that a query projects is not a
hidden column.

## Format

Written either as a shortcut string or as a mapping with a `type`:

| type | options | shortcut |
|---|---|---|
| `number` | `precision` (0–20), `abbreviate`, `delimiter`, `separator`, `units` | `number:2:abbreviate` |
| `currency` | the same, plus `unit` (default `$`); precision defaults to 2 | `currency:2:€` |
| `percent` | `precision`, default 2; the value is a fraction, 0.12 is 12% | `percent:1` |
| `date`, `datetime` | `pattern`, strftime with `%{quarter}` | `date:short`, `date:long`, `date:iso`, `date:%b %Y` |
| `template` | `template`, text with `{{...}}` slots | `template:https://x.io/{{value}}` |
| `raw` | none: no format | `raw` |

An unknown type or option is refused at deploy time and in the spec,
naming what the type takes. Strata's `html` type is gone: write
`type: template` with the markup and `display_type: html` to render it.
Strata's `javascript` type is not supported: a model does not carry code
for its clients to run.

Each declarative type maps onto an Excel or Sheets number format. A
template and every display type are a UI's concern and have no export
form.

## Display type

A name, or a mapping with a `type` and that type's options:

| type | options | data types |
|---|---|---|
| `link` | `href`, `label` (templates); without `href` the formatted value is the href | any |
| `email` | | string |
| `phone` | | any |
| `image` | `alt` (template) | string |
| `html` | | string |
| `markdown` | | string |
| `transcript` | | string |
| `json` | | string |
| `x-...` | anything | any |

`url` and `phone_number`, strata's names, are read as `link` and `phone`.
A type that starts `x-` belongs to the client, so an application can add
a renderer without an engine release. It passes through unchecked. Any
other unknown type is refused.

Format runs first, then display. For a link whose text is not its
target, the format makes the text and the display type's `href` builds
the target:

```yaml
format: number:0
display_type: { type: link, href: "https://crm.example.com/accounts/{{value}}" }
```

## Geo

`geo` says what place a field's value is, or, for a field whose values
are labels like Northeast, which places each value stands for. It is
written on a field only, never on a projection.

```yaml
- name: Country
  geo: country                                       # a column of country names
- name: Store State
  geo: { level: state, coding: code, country: US }   # MD, VA: codes, in the US
- name: Region
  geo:                                               # each value is a group of places
    level: state
    coding: code
    country: US
    members:
      Northeast: [MD, VA, NY]
      West: [CA, OR, WA]
      EMEA: { level: country, coding: iso2, members: [GB, FR, ES] }
```

| key | what it says |
|---|---|
| `level` | `continent`, `country`, `state`, `county`, `city`, `postal_code`, `latitude`, `longitude`, `point`. `province` reads as `state`, `zip` as `postal_code` |
| `coding` | how places are spelled. Country: `name` (the default), `iso2` (GB), `iso3` (GBR). State: `name` (the default), `code` (MD), `iso` (US-MD), `fips` (24). County: `name` (the default), `fips` (24005: the state's two digits, then the county's three). Point: `latlng` (the default, `38.9,-77.0`, latitude first), `wkt` (`POINT(-77.0 38.9)`, longitude first), `geojson`. Other levels take none |
| `country` | a two-letter ISO code, on a state, county, city or postal code (a table of US cities says `country: US` with no country column). `fips` is US only: `country: US` is filled in when absent, and another country or a `country_field` is refused. Required with `coding: code` unless `country_field` is given, since a bare state code means nothing without its country; optional on a postal code (10115 is in New York and in Berlin) |
| `country_field` | a dimension holding each row's country, on a state, county, city or postal code, for a table of places in many countries. Not with `country` |
| `state_field` | a dimension holding each row's state, in any coding, on a county, city or postal code (Springfield is in Illinois and in Missouri; Douglas County is in twelve states) |
| `members` | the field's values, each mapped to its places: a list at the mapping's own level, coding and country, or a mapping with a `level` (and `coding`, `country`) of its own and a list of `members`. No deeper nesting, and none on a latitude or longitude |

A county's name is often not enough alone. A value may carry its
state (`Harris County, TX`), or `state_field` names the dimension
that holds it. With neither, the field loads with a warning that starts
with its code, `geo_county_without_state`, since a column may hold only
names that are unique and the loader never reads the data. In
`members` the loader does read the names: it warns of the ones written
without a comma and names them. A FIPS code is exact alone.

A FIPS code is digits, and a column stored as a number loses its
leading zero (6037 is Los Angeles, 06037), so a numeric field is
accepted and a client pads it, to two digits for a state and five for
a county. In `members` the loader pads a code written as a number and
refuses one of another width; one written as text is taken whole.

A `point` is one value holding both coordinates, so nothing pairs it
with another column. A model with the two in separate columns can make
one: a dimension with `expression: concat(lat, ',', lon)` and `geo:
point`. Separate `latitude` and `longitude` fields stay as they are.

A name is the short form: `geo: state` is `{level: state, coding:
name}`. `members` is the only thing that tells a grouping field from a
place field. The engine holds no table of places: it checks the form,
not that MD is a state, and leaves matching to the client's map. A
place listed under two values loads with a warning. A value of the
column with no key in `members` has no places; the engine never reads
the data to know.

Sent out, every `geo` is complete: the level's own name, the coding
filled in, and each member a whole mapping of level, coding, country and
places, so a client draws one value without reading the outer keys. A
client's rule: no `members`, the cell is a place; with `members`, look
the cell up and merge the shapes of its places.

### A parent named by a dimension

```yaml
- name: Country
  geo: { level: country, coding: iso2 }
- name: Province                     # every state and province in the world
  geo: { level: state, coding: code, country_field: Country }
```

`country_field` and `state_field` name a dimension whose value, in the
same row, is the place's parent. The loader checks that the dimension
exists, that some table reaches both it and the field (so they can be
projected together), and, when the dimension has a `geo` of its own,
that it is a place at the parent's level and not a grouping field. Its
coding says how the parent is spelled; with no `geo`, names. Only a
place field takes one: a grouping field's `members` are written out,
since a rolled-up row no longer holds the places under it.

In `fields` the reference goes out resolved: `country_field: {name,
uid, coding}`. On a result column it becomes the column that holds it:

```json
"geo": { "level": "state", "coding": "code", "country": { "column": "Country", "coding": "iso2" } }
```

so a client reads each row's country from that cell; `country` is a
string for a fixed ISO code and a mapping for a column. The parent
counts only projected as it is, with no decorator; `hidden: true`
carries it without showing it. A query that does not project it is
still planned: the column's `geo` goes out without a country and the
answer carries a warning, `geo_country_not_projected` (or
`geo_state_not_projected`), naming the dimension to add. The engine adds
no column the query did not ask for.

## Templates

A template is text with `{{name}}` slots. On a **field** the only slot is
`{{value}}`, the value being shown. A model does not know which other
columns a query will carry, so a field's template that names any other
slot is refused when the project loads.

On a **projection**, a slot may also name another column of the same
query, as the result names it: its alias, or the name a decorator gives
it, such as `Month(Date)`. The slot is matched without regard to case and
sent spelled as the column is, so a client looks it up in the row
exactly. A slot that names no column of the query is refused, and the
refusal lists the query's columns. To carry a column only for a template,
project it with `hidden: true`. The engine never adds one silently.

`{{value}}` always means the value. A column named "value" cannot be read
by a slot. Values are substituted as they are, so a client rendering
`html` has to sanitize.

## Which format a column gets

The first of these that says something:

1. **The projection's own**, in the query. `raw` there clears every
   other, guessed ones included.
2. **A decorator that changes what the value is**, over the field's: a
   share of a currency field is a percent, not money.
3. **The field's**, in the model.
4. **One guessed from the type**, when nothing above gave one:

| data type | guessed format |
|---|---|
| integer, bigint, as a measure | `{type: number, precision: 0}` |
| integer, bigint, as a dimension | none: likely an id or a year |
| decimal | `{type: number, precision: 2}` |
| date, or a date truncated to a day or week | `date:short` |
| truncated to a month, a quarter, a year | `%b %Y`, `%Y Q%{quarter}`, `%Y` |
| date_time | `datetime:short` |
| string, boolean, binary | none |

Each column says which of the four gave its format as `format_source`:
`projection`, `decorator`, `field` or `default`, so a UI can tell a
guess from a choice. A column with no format has neither key.
A `sql` run, a statement the caller wrote, has no plan and is given no
format.

## Decorators

A decorator that changes what the value is changes how it is shown:

| decorator | effect |
|---|---|
| truncate | keeps the field's format and display, and sends `grain` so a client can pick a pattern (a month is not shown as a day) |
| extract | drops both, the geo and the data type, and sends `extract`: a weekday is not a date |
| contribute, temporal `percent_change`, window `percent_rank`/`cume_dist` | become `{type: percent, precision: 1}`, data type decimal, no display type |
| window `rank`, `dense_rank`, `row_number`, `ntile`, `count` | become `{type: number, precision: 0}`, data type integer, no display type: a rank is not money |
| other windows, customize, plain temporal | keep the field's |

Wherever a decorator drops the display type it drops the field's `geo`
too: a rank of states is not a state. A projection's own format and
display type still win over all of this.

## Where they come out

- **`sql` and `explain`** answer with `columns`, one per column of the
  final SELECT and in its order: `name`, `kind`, `field_uid` (absent for a
  calculation), `calculation`, `data_type`, `grain`, `extract`, `format`,
  `display_type`, `geo`, `hidden`. A column from a visitor's rewrite, such as a
  share of the total computed as a calculation, is reported as the
  projection the caller wrote.
- **`/run` and `GET /results/{id}`** send `columns` with each column's
  stored `name`, `type` and `arrow_type`, and the plan's values for it
  beside them, matched by position when the names agree. A cache hit is
  shown as the request that hit it says, since two queries that plan to
  the same statement may format it differently; read again by id, a
  result is shown as the run that made it said.
- **The run manifest's `columns`** carry the same values, taken from the
  plan by position. A column the transport names differently at that
  position falls back to the model lookup by name.
- **`fields`** includes a field's `format`, `display_type` and `geo`
  when it has them.
- **MCP** keeps these lean: `fields` sends the format's type alone, so an
  agent knows 0.12 is 12% or that an amount is money, and no display
  type. A place's `geo` is its level alone (`geo: state`); a grouping
  field's is left out, since its values are labels and not states. `sql` and `explain` send `columns` only for the columns that have
  a format the model or the query gave, as `{name, format: <type>}`, and
  no `columns` key when none do. The `run` and `result` tools send the
  same: a format's type, never a guessed one, no display type.

## Snapshot

`Field.display_type` and `Field.geo` are new and default when absent, so
snapshot format 2 still reads older snapshots and needs no new number.
`Field.format` keeps its JSON shape: the loader now writes the checked
shape, and a snapshot written before it loads as it was.
