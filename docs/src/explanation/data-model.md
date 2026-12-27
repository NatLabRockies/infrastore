# Data Model

The data model mirrors the time-series concepts originally developed in
[InfrastructureSystems.jl](https://github.com/Sienna-Platform/InfrastructureSystems.jl): a
**component** (or supplemental attribute) owns one or more named time series, and each time series
may exist in several variants distinguished by **features**.

This page covers the **catalog** side of that — who owns a series, what distinguishes two series
that share a name, how a row is filed, and how it is addressed once stored. Two neighbors cover the
rest: [Time-Series Types](./time-series-types.md) for what the six types mean and which to reach
for, and [Time References](./time-references.md) for how a series' timestamps are spelled.

## Owners

Every time series belongs to an owner, identified by three fields:

| Field            | Type            | Meaning                                                       |
| ---------------- | --------------- | ------------------------------------------------------------- |
| `owner_id`       | `i64`           | Stable identity of the owning object (a component identifier) |
| `owner_type`     | string          | The owner's concrete type, e.g. `"Generator"`                 |
| `owner_category` | `OwnerCategory` | `Component` or `SupplementalAttribute`                        |

`owner_id` is a signed 64-bit integer identifier. The **owner identity is the pair
`(owner_id, owner_category)`**: both participate in the association's uniqueness constraint, while
`owner_type` is descriptive. Component and supplemental-attribute integer-id streams are
independent, so the same `owner_id` can name a component **and** a supplemental attribute at once —
the category disambiguates them, keeping the two owners' series distinct. Owner-scoped operations
therefore take the category alongside the id (see [Identity](#identity)).

## Features

Two series can share an owner and a name yet differ — for example a load profile for model year 2030
versus 2050. **Features** disambiguate them. A feature map is a set of typed key/value pairs:

```python
features = {"model_year": 2030, "scenario": "high", "calibrated": True}
```

Feature values are one of four kinds: `int`, `float`, `bool`, or `str`. Internally the map is sorted
by key (a `BTreeMap`), which gives a stable order for hashing and for the uniqueness constraint.

### Reserved feature names

A feature name may not collide with a field of a time series or of the [identity](#identity) a row
is filed under. Consumers routinely spread a feature map into a keyword-argument query — for example
`list_metadata(...; name = "load", model_year = 2030)` — and a feature called `name` or `resolution`
would shadow the real field there and silently change what the query means. Adding a time series
with one of these names raises `InvalidParameter`:

```text
application_data, component_field, count, data, data_hash, dtype, element_shape, element_type, ext,
features, horizon, id, initial_timestamp, interval, length, name, owner_category, owner_id,
owner_type, per_unit_of, percentiles, quantity_kind, resolution, scenario_count, time_reference,
time_series_type, timestamps, unit_system, units
```

`dtype` and `ext` no longer name metadata fields — `element_type` and `application_data` replaced
them — but both stay reserved. `dtype` is still how every binding spells a `TypedArray`'s physical
type, and a consumer still passing the retired `ext=` should fail loudly rather than have it
silently accepted as an ordinary feature.

The match is exact and case-sensitive, like every other identifier in the catalog: `resolution` is
rejected, while `Resolution` and `resolution_hours` are ordinary feature names. The rule applies to
writes only, so a store written before it existed stays readable and its series can still be listed
and removed.

## Identity

Every association is filed under a tuple that must be unique:

```text
identity = (owner_id, owner_category, time_series_type, name, resolution, interval, features)
```

This is what the catalog de-duplicates on — it is **not** how a caller addresses a series. That is
the [association id](#association-ids) below. Two series with the same identity cannot coexist —
attempting to add a duplicate raises `DuplicateTimeSeries`. Change any element of the tuple (a
different `name`, a different `model_year` feature, a different `resolution`, a different forecast
`interval`, or a different `owner_category`) and you have a distinct series. `interval` is `NULL`
for the static types (which never carry one); for forecasts it lets two series of one variable at
the same resolution but different intervals (e.g. a day-ahead and a real-time forecast) coexist as
distinct series. Because `owner_category` is part of the key, a component and a supplemental
attribute that share a numeric `owner_id` keep entirely separate sets of series.

```mermaid
flowchart LR
    OWNER["owner_id=42, category=Component, type=Generator"]
    OWNER --> K1["name=load<br/>year=2030"]
    OWNER --> K2["name=load<br/>year=2050"]
    OWNER --> K3["name=max_active_power"]
    K1 --> A1[("array A")]
    K2 --> A2[("array B")]
    K3 --> A1

    style OWNER fill:#4a9eff,color:#fff
    style K1 fill:#17a2b8,color:#fff
    style K2 fill:#17a2b8,color:#fff
    style K3 fill:#17a2b8,color:#fff
    style A1 fill:#28a745,color:#fff
    style A2 fill:#28a745,color:#fff
```

Note that two different series (`K1` and `K3` above) can point at the _same_ underlying array. An
identity is a metadata concept; the array is shared by
[content addressing](./content-addressing.md).

## Association IDs

Every catalog row has an **`id`**: a plain integer, assigned by the store, that names _that row_. It
is **the** way to address a series — every read, removal and copy takes one.

The identity above describes a series: owner, name, resolution, features. An id names the row the
store filed it under. That difference is the point: a consumer that wants to record "this
generator's cost curve is _that_ series" inside its own object model would otherwise have to embed
the whole identity tuple, and keep it in step with every change to it. An id is one integer, and
nothing moves it: a name is fixed once written, so the two can never drift apart.

```julia
id = add_time_series!(store, 42, "ThermalStandard", Component, cost_curve)
generator.operation_cost.variable = id   # one integer, stored in the model
```

The surface splits in two along that line. **Identify** — `list_metadata` and its by-id companions —
answers which series exist and hands back the id for each. **Act** — every read, removal and copy —
takes that id. A caller that knows a series only by its attributes does the first half once and
keeps the id; there is deliberately no combined resolver, because the two halves have different
costs and a caller that repeats a lookup it could have cached should be able to see that it is.

Three properties make an id safe to persist:

- **It is never reissued.** Deleting a row strands its id permanently. A reference to a deleted
  series stops resolving — it can never come back meaning a _different_ series, which is the failure
  a recycled row number would cause silently, with no foreign key anywhere to catch it.
- **It survives the operations that change a series' description.** A rename or a reassignment to a
  new owner keeps the id, as do `compact` and a save-and-reopen. Those are `UPDATE`s and file
  copies, not new rows.
- **It is not part of identity.** Two series differing only in id are the same series to the
  uniqueness rule and to both content hashes. It describes the _row_, not the data.

**The store assigns it; no add accepts one.** Not `add_time_series`, not a bulk add, and not either
association catalog's `attach` / `link`. This is what makes "never reissued" a guarantee rather than
a convention: `AUTOINCREMENT` only ratchets its counter upward, so an assigned id is never handed
out twice, while a caller free to name one could re-file a retired id and make a stale reference in
some consumer's model quietly resolve to a different series. The association row types carry an `id`
field because a listing populates one, but it is an output — an add ignores it, so a row read from
one store and attached to another is filed under a fresh id there.

What an id does _not_ do is travel between stores. It is the row's number in one catalog, so a
`merge` assigns fresh ids in the destination, and two stores holding identical content will disagree
about them. The one place ids do cross a boundary — and the one writer that files rows under ids it
was given — is the [OpenAPI document round trip](../reference/file-format.md), where preserving them
is the whole point: an import that assigned fresh ids would leave every reference the document
carries pointing at the wrong series. That wire form spells the field `association_id` — in a
document traveling beside components and supplemental attributes, an unqualified `id` would not say
which id it is — and the schema requires it on every time-series row. Because the import is the only
door, the guarantee holds there too: a supplied id must sit above the destination catalog's counter
(`DuplicateAssociationId` otherwise, so a document's ids fit a fresh store but not one that has
issued ids of its own), and a document supplies one for every row or for none. Neither association
catalog's wire form carries an id at all, so both always assign.

The same round trip carries two fields the schema gained late: `array_shape`, the stored array's
full native shape (`[length, *element_shape]` in the catalog's terms, where the schema's
`element_shape` is only the per-step trailing shape), and `time_reference`. Both exist so an
imported row is _identical_ to the exported one — the forecast layouts above are conventions the
caller owns, so the native shape cannot be rebuilt from `horizon` and `count`. Neither is required:
a producer predating them writes rows without them, a reader that does not know them ignores them,
and an import that finds them absent falls back to the schema's own fields.

### Reading an artifact back from arrays plus a document

Those two fields exist so that a document can stand in for the catalog entirely. A consumer that
already ships the association rows in JSON of its own — PowerSystems writes a `system.json` beside a
`time_series.h5` — carries the `.sqlite` half for nothing: the arrays are the part that cannot be
reconstructed, and the catalog can be replayed. `Store::open_without_catalog` is the way in. It
opens the array half of an artifact whose catalog is absent and mints an empty one carrying the
array file's _own_ generation stamp, so the rebuilt pair opens normally ever after; an ordinary
`open` cannot, because a stamped array file beside an unstamped catalog is exactly the half-finished
save the paired-stamp check exists to catch.

All six of the types the wire contract defines make the trip, including `NonSequentialTimeSeries` —
which needs one field the others do not. (A `PersistentTimeSeries` does not: it is an
infrastore-local extension outside the six-type `oneOf`, so the export omits its rows and the import
refuses them. A store holding them still exports the rest, but a restore from arrays plus a document
alone will not carry them.) Its timestamp vector lives in the store rather than the document,
content-addressed so a cohort sharing one axis stores it once, and the values cannot imply which
axis a row is on: arrays are content-addressed too, so two irregular series with byte-identical
values on _different_ axes share one stored array and only the catalog's `timestamps_hash`
distinguishes them. An import that guessed would hand back another series' timestamps. So the wire
form **locates** the axis, as `timestamps_uri` — the same kind of field `uri` is for the values, and
a locator rather than the vector itself precisely because the axis is shared, where inlining it
would repeat the whole vector on every row of the cohort. The axis ships in the array file alongside
the arrays, so the import resolves the locator against the store; a row missing it, or naming an
axis the store does not hold, is refused.

Both imports validate every incoming row against the schema bundle the `power-openapi-models` crate
carries before decoding it, so a document that drifted from the contract is refused in the schema's
own terms — the row, the field, and what was expected — rather than by whatever the generated type
happens to notice first. A failed `oneOf` reports its closest branch, which keeps the error
specific.

`initial_timestamp` takes one of two RFC 3339 forms, and the row's `time_reference` fixes which. A
`zoneless` series is written as a `date-time-local` (no offset); a `utc`, zoned, or unspecified
series is written as a `date-time` with `Z`; a `FixedOffset` series is written at its own offset. A
`Zone` series is also written with `Z`, because the core never resolves a zone name; the row's
`time_reference` still names the zone. The import is the inverse. A `date-time-local` is never read
as UTC: with no `time_reference` it makes a `zoneless` series. A form that contradicts the
`time_reference` — no offset with `utc`, or an offset with `zoneless` — is refused.

Each of the three catalog tables keeps its own independent counter, so an id is only meaningful
alongside the table it came from.

Writes report the id they used, and reads take one:

| Direction  | Rust                               | Python                 | Julia                  |
| ---------- | ---------------------------------- | ---------------------- | ---------------------- |
| Write      | `add_time_series` → `TimeSeriesId` | → `int`                | → `Int64`              |
| Identify   | `list_metadata`                    | `list_metadata`        | `list_metadata`        |
| …by id     | `list_metadata_by_ids`             | `list_metadata_by_ids` | `list_metadata_by_ids` |
| Resolve    | `get_metadata_by_id`               | `get_metadata_by_id`   | `get_metadata_by_id`   |
| Validate   | `association_exists`               | `association_exists`   | `association_exists`   |
| Read       | `read_by_ids`                      | `read_by_ids`          | `read_by_ids`          |
| Read one   | `read_by_id`                       | `read_by_id`           | `read_by_id`           |
| Read range | `read_by_ids_range`                | `read_by_ids_range`    | `read_by_ids`          |
| Remove     | `remove_by_ids`                    | `remove_by_ids`        | `remove_by_ids!`       |

In the Rust core an id is the newtype `TimeSeriesId`, so an `owner_id` cannot be passed where a
series id belongs; the dynamic bindings exchange a plain integer.

`association_exists` fetches no row, so a consumer can check every reference in its model on load
rather than discovering a dangling one mid-simulation.

`read_by_ids` and `remove_by_ids` both refuse a set containing an id that names no row — the read
returns nothing, the removal removes nothing. That is deliberate: a caller working from references
it recorded earlier has a model that disagrees with the store, and since an id is never reissued the
disagreement will not resolve itself. Sift the set with `association_exists` first when some
references are expected to have gone.

`read_by_id` is the single-id read, and it also takes the slice: a `start_time` plus a `len` of
timesteps or a `count` of windows. Both halves happen in one call because the primary-key lookup
already returns the row the window resolves against — a consumer holding an id spends nothing to
learn a series' `resolution` or `count` before asking for the second day of it. A window is
_checked_, where `read_by_ids_range` _clips_: a start off the series' own grid, or an extent running
past its end, is an error rather than the smaller answer a range would return. A range says
"whatever lies between these bounds" — which is what an export wants, knowing the bounds and not the
step count — while a window says "these exact steps", and a caller that asked for 24 and silently
received 3 has a bug the store can see and it cannot. What a range clips _to_ is type-specific: a
regular series' value covers its step, so a `start` inside a step selects that step and the sliced
`initial_timestamp` can precede `start`; an irregular series' value is an instant, so only
timestamps at or after `start` are selected; and a forecast window is a whole array with nothing
partial to return, so a forecast's `start` must be a window boundary at or before the last window
(an error otherwise) and only its `end` clips. A `start` earlier than the _first_ window is the one
exception, and it clips: there is no partial window before the first one, only no window at all, and
refusing it would fail every export window wider than the data. See
[Reading a time range](../reference/rust-api.md#reading-a-time-range).

### A calendar period is not closed under slicing

A `SingleTimeSeries` and a dense forecast are each stored as an anchor, a period, and a count, so a
sliced read has to describe its answer the same way — anchored at the slice's own first point. For a
fixed period that is exact. For a `Period::Months` it is not, because the end-of-month clamp is not
associative: a grid stepping monthly from Jan-31 is Jan-31, Feb-29, Mar-31, but re-anchored at its
own Feb-29 it becomes Feb-29, Mar-29, Apr-29 — the stored values under dates the store does not
hold. No anchor fixes it, because the sub-grid keeps the _original_ anchor's day of month and no
instant in the slice carries it.

So such a slice is **refused** (`InvalidParameter`) rather than answered with a grid that is not the
one stored — the values would be right, the dates wrong, and nothing would signal it. The refusal is
narrow: it needs a calendar period, an anchor on a day some month is too short for, and a slice
starting at a clamped point and running past it. Read the series whole and slice the materialized
timestamps, or store the instants explicitly with `NonSequentialTimeSeries`.
`transform_single_time_series` is held to the same rule at _write_ time, since each window of the
view it derives is a run of the source's own steps described that same way.

### The owner guard

`read_by_id` and `remove_by_ids` each take an optional **expected owner** — `read_by_id_for_owner` /
`remove_by_ids_for_owner` in the Rust core, an `owner=(id, category)` keyword in Julia, keyword-only
`owner_id` / `owner_category` in Python, `has_owner` beside the two across the C ABI. The row is
held to that owner, and one belonging to anyone else is `OwnerMismatch` rather than a read or a
delete.

It exists because the two halves cannot be checked separately. An id is the whole address and it
survives `replace_owner`, so a consumer whose model says "this component's series" — and which
therefore wants to confirm the owner before acting — has a window between the confirming call and
the acting one. A reassignment landing in that window makes the removal retire the _new_ owner's
series, which is exactly what checking the owner was meant to prevent. Passing the owner into the
call closes the window: the check and the act are one transaction. On the read side there is no
window either way, but the guard is still the cheaper spelling — the owner comes off the same row
the values are materialized from, so it costs nothing, where a separate check is a second round
trip.

## Optional Descriptors

Each association can also carry:

- **`units`** — a free-form, end-user-facing label such as `"MW"`. No dimensional analysis is
  performed.
- **`quantity_kind`** — what kind of physical quantity the values measure, e.g. `"ActivePower"`,
  `"Energy"`, `"Length"`. Free-form; the recommended vocabulary is a
  [QUDT](https://www.qudt.org/pages/QUDToverviewPage.html) `QuantityKind` local name. It sits
  _above_ `units` rather than duplicating it, for two reasons. A units library's dimensional
  analysis cannot separate active from reactive power — both are `[M L^2 T^-3]` — but a quantity
  kind can. And when `unit_system` is `component_base` the values are per-unit and therefore
  dimensionless, so this is the only surviving record of what they measure and which base converts
  them back. The column is deliberately unconstrained: the composite economic quantities an energy
  modeler needs (`$/MWh`, `MMBtu/MWh`) are exactly where QUDT's coverage thins out.
- **`unit_system`** — which basis the values are expressed in: `natural_units` (the units named by
  `units`) or `component_base` (per-unit against the owning component's own base). This is the
  per-unit declaration power-systems modelers know as the _unit system_; PowerSystems.jl spells the
  same idea `UnitSystem`, with `NATURAL_UNITS` and `DEVICE_BASE`. It is a **label, not a
  conversion**: the store holds no base value and rescales nothing, so converting `component_base`
  values back to natural units is the consumer's job, using the base that lives on the owning
  component in its own object graph. Unset means _unspecified_, which is deliberately **not** the
  same as `natural_units` — every association written before this field existed is unset, and
  reading those as natural units would assert a basis nobody declared.
- **`component_field`** — the field on the owning component whose value these values are the
  time-varying form of, e.g. `"max_active_power"` or `"rating"`. Free-form and never interpreted: it
  names a field in the consumer's own object model, which the store has no view of. It records what
  the values are _for_, where `name` only says which series they are — the two coincide by
  convention in many models but are not the same thing, since one component may carry several series
  for one field (a forecast and an actual, a set of weather years) and `name` is part of a series'
  identity where this is not. Named for the common case; when the owner is a supplemental attribute
  it names a field on that attribute.
- **`per_unit_of`** — the field on the owning component that the values are a fraction of when
  `unit_system` is `component_base`, e.g. `"base_power"` or `"storage_capacity"`. Free-form and
  never interpreted by the store, which also does not enforce any relation to `unit_system`.
  Descriptive, so it sits outside a series' identity and outside both content hashes. It is not a
  filter.
- **`time_reference`** — how this series' timestamps were _spelled_: `utc`, `zoneless`, a fixed
  offset (`-07:00`), or an IANA zone name (`America/Denver`). See
  [Time References](./time-references.md), which this one deserves a page of its own for.
- **`application_data`** — an opaque, **package-owned** extension payload stored verbatim (typically
  JSON) that a binding writes and reads for its own purposes. The store never parses or interprets
  it, and end users are not expected to set it. Element typing does _not_ live here: that is
  `element_type` below, a first-class column the store owns and validates. This is also where
  application _policy_ about a series belongs — a consumer's rule for collapsing a
  [`PersistentTimeSeries`](./time-series-types.md#persistenttimeseries) to a scalar, say. Such a
  rule is not storage, and it gets no catalog column.
- **`element_type`** — what the array's elements _mean_, in the store's own language-neutral
  vocabulary: a dtype spelling (`f64`, `i64`, …) for plain numbers, else `tuple(N,dtype)` or one of
  the function-data kinds (`linear_function`, `quadratic_function`, `piecewise_linear`,
  `piecewise_step`). It supersedes a separate physical `dtype`: the dtype of the stored bytes is
  derived from it. Unlike `units` and `application_data` it is _not_ inert — the write path
  validates the array's dtype and per-step shape against it. See
  [Element types](../reference/element-types.md).

`units`, `quantity_kind`, `unit_system`, `time_reference`, `component_field`, `per_unit_of`, and
`application_data` are recorded in metadata and returned on read, but they do not affect identity or
storage: they are absent from the key and from both content hashes, so two series differing only in
a descriptor are a duplicate.

`component_field` is the one descriptor that is also a **filter** (`ListFilter::component_field`,
and its equivalent in every binding): "every series that varies this field", alone or scoped to one
owner. Being descriptive rather than identifying, it narrows a listing but never addresses a single
row on its own — one component may carry several series for one field, distinguished by name or
features. It matches exactly and case-sensitively, and a series that declares no `component_field`
matches no value, so the filter cannot select the rows that left it unset.

## Associations Between Entities

Beyond owning time series, catalog entities can be related to each other. The catalog records two
such relationships, in two separate tables, because they are not the same kind of thing: attaching
an attribute to a component and wiring one component to another have different identities and
different query patterns.

### Supplemental attributes attached to components

| Field                            | Meaning                                  |
| -------------------------------- | ---------------------------------------- |
| `component_id`, `component_type` | The component carrying the attribute     |
| `attribute_id`, `attribute_type` | The supplemental attribute being carried |

**Identity is the `(component_id, attribute_id)` pair.** The type names are denormalized labels, not
part of identity: re-attaching the same pair under different type names is a duplicate and is
rejected. One attribute may be attached to many components, and one component may carry many
attributes; only the exact pair is constrained.

### Parent/child edges between components

| Field                      | Meaning                                          |
| -------------------------- | ------------------------------------------------ |
| `parent_id`, `parent_type` | The parent component, e.g. a generator           |
| `child_id`, `child_type`   | The child component, e.g. the bus it connects to |

Both endpoints are always components, so unlike time-series owners there is no category to
disambiguate. **Identity is the ordered `(parent_id, child_id)` pair** — the reversed pair is a
different edge. There is no relationship-kind column, so a given pair may be related at most once.

### Properties shared by both

Two consequences of the deliberate absence of cascades, and of foreign keys between these tables:

- **Associations and time series are independent in both directions.** Removing a component's time
  series does not remove its attribute attachments or its edges, and removing either does not touch
  any series. A consumer that wants both effects makes both calls.
- **The store never observes a deletion it did not perform.** Components and attributes live in the
  consumer's object graph, so a cascade could never fire; consumers call the matching `remove_*`
  with the appropriate filter instead.

Filtering takes lists of **concrete** type names, rendered into SQL `IN (…)`. Expanding an abstract
type into its subtypes stays in the calling language, where the type hierarchy lives.

> Terminology: rows of the `time_series_associations` table — the owner-to-time-series records
> described above — are also called "associations" throughout this documentation and the code. They
> are unrelated to the entity-to-entity tables described in this section.

Both are available in the Rust core, the C ABI, Julia, Python, and the `infrastore` CLI (`attach` /
`detach` / `link` / `unlink`); neither is exposed over the read-only gRPC server. The
supplemental-attribute surface is the wider of the two (it carries counts and a grouped summary)
because each of its operations is driven by an existing consumer; the parent/child surface is
deliberately narrower for now.

### Registering owners

By default the store takes an owner id on trust: it accepts a time series for a component that does
not exist, and never learns that one was deleted. A consumer that wants the store to check says so
once, with `require_owners`, on a new store before it adds anything. It then registers its
components and supplemental attributes, each with its type, its name, and the ids it refers to. In
such a store:

- a time series or association must name a registered owner, with its category and type;
- names are unique within a type, and a reference must be to a registered owner;
- an owner that another refers to cannot be removed, and removing one takes its time series and
  associations with it, in one transaction.

SQLite checks the first two with foreign keys, which the store turns on for a catalog that requires
owners and off for every other. The choice is kept in the file and cannot be undone.

The store records no more of a component than that. A store that does not require owners behaves as
it always has, and has no registry: registering an owner in it is an error, because nothing would
check it. The registry is available only in the Rust core.

## Store attributes

Everything above describes a _row_: a series' `application_data`, a component's supplemental
attributes, an edge between two components. **Store attributes** describe the artifact itself.

A store attribute is a key/value pair recorded once per store — who built it, from what source
system, under which of the consumer's own schema versions. The store never interprets a value, in
exactly the same spirit as `application_data`: keys and values are TEXT, nothing here participates
in any identity, hash, or query, and a caller wanting structure stores JSON.

```rust,ignore
store.set_store_attribute("creator", "sienna-build")?;
store.set_store_attribute("source_system", "WECC 2032 ADS")?;
assert_eq!(store.get_store_attribute("creator")?.as_deref(), Some("sienna-build"));
```

Note the term and the prefix. In this project a bare "attribute" means a _supplemental_ attribute
(above) and a bare "metadata" means a `TimeSeriesMetadata` row, so every identifier for this feature
carries `store_`: `set_store_attribute`, `list_store_attributes`, the CLI's `store-attr`, the
`store_attributes` table. Neither misreading is available.

Four rules are worth stating outright:

- **A set replaces.** `key` is the primary key, so an artifact records one creator rather than a
  history of them.
- **An absent key is `None`, not an error.** A consumer asking whether the artifact carries a key is
  asking a question, the same reading [`get_metadata_by_id`](#association-ids) takes. A key set to
  the empty string is _present_; every binding keeps the two distinguishable.
- **`infrastore.` is reserved**, refused on removal as well as on write, so the store can stamp
  facts of its own later without colliding with a consumer's keys — and so a reserved key cannot be
  worked around by deleting it.
- **Attributes are content.** `is_empty` reports `false` for a store holding nothing but provenance:
  those rows are the consumer's own text, recoverable from nowhere else, and a consumer that skips
  writing an "empty" store would drop them with no error.

They live in the catalog, so they travel with `persist_to` and `persist_catalog`, survive `compact`
(which rewrites only the array half), and come across with `open_copy`. `open_without_catalog` mints
an empty set, since there is nowhere else for them to have been. They are **not** carried by the
OpenAPI export or import: the schema has no place for them.

Available in the Rust core, the C ABI, Julia, Python, and the CLI (`store-attr`, plus
`store_attributes` in `store-info`); the read-only gRPC server carries the read half
(`ListStoreAttributes`, `GetStoreAttribute`).

The CLI's two cross-store commands take a position rather than ignoring the table. `merge` is
additive with the **destination winning**: a merge brings data into an artifact that already has an
identity, so a key the destination lacks is copied, a key both sides agree on is a no-op, and a
disagreement is reported and left as the destination has it. `diff` gives them a section of their
own — there is no series identity to pair them on — and counts a difference toward its nonzero exit.
