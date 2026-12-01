"""Type stubs for the `infrastore` extension module.

Hand-written (see API_DESIGN_PLAN_2.md, item 3.1). A pytest guard
(`python/tests/test_stubs.py`) asserts every public runtime name and method
appears here; keep the two in sync.
"""

from datetime import datetime, timedelta
from types import TracebackType
from collections.abc import Sequence
from typing import Any, Literal, NotRequired, TypeAlias, TypedDict, final

import numpy as np
from numpy.typing import NDArray

# A period is passed as an ISO-8601 duration string (e.g. "PT1H", "P1M") or a
# datetime.timedelta; it is always returned as an ISO-8601 string.
Period = str | timedelta
# What `to_arrow()` returns: a `pyarrow.Table`. Spelled as an alias rather than
# the class itself because pyarrow is an optional extra (`infrastore[arrow]`)
# that ships no `py.typed` -- naming it here would make type-checking this stub
# depend on a package most callers have not installed and that has no stubs of
# its own. The docstrings name the real type.
ArrowTable = Any
TimeSeriesData = (
    SingleTimeSeries
    | NonSequentialTimeSeries
    | PersistentTimeSeries
    | Deterministic
    | Probabilistic
    | Scenarios
)
FeatureValue: TypeAlias = bool | int | float | str
FeatureMap: TypeAlias = dict[str, FeatureValue]
TimeSeriesTypeName: TypeAlias = Literal[
    "SingleTimeSeries",
    "NonSequentialTimeSeries",
    "PersistentTimeSeries",
    "Deterministic",
    "DeterministicSingleTimeSeries",
    "Probabilistic",
    "Scenarios",
]
OwnerCategoryName: TypeAlias = Literal["Component", "SupplementalAttribute"]
StaticTimeSeriesTypeName: TypeAlias = Literal[
    "SingleTimeSeries", "NonSequentialTimeSeries", "PersistentTimeSeries"
]
UnitSystemName: TypeAlias = Literal["natural_units", "component_base"]
DtypeName: TypeAlias = Literal[
    "f64", "f32", "i64", "i32", "u64", "bool", "i16", "i8", "u32", "u16", "u8"
]

class TimeSeriesCountSummaryRow(TypedDict):
    """One association-count group keyed by owner and complete temporal axis.

    ``time_step_count`` is the horizon length for forecasts. ``window_count``
    is their forecast count. Fields not applicable to the stored type are None.
    """

    owner_type: str
    owner_category: OwnerCategoryName
    time_series_type: TimeSeriesTypeName
    initial_timestamp: str | None
    time_reference: str | None
    resolution: str | None
    time_step_count: int | None
    timestamps_hash: str | None
    horizon: str | None
    interval: str | None
    window_count: int | None
    count: int

__version__: str

# ---- Exceptions ------------------------------------------------------------

class TimeSeriesError(Exception): ...
class NotFoundError(TimeSeriesError): ...
class OwnerMismatchError(TimeSeriesError): ...
class DuplicateTimeSeriesError(TimeSeriesError): ...
class DuplicateAssociationError(TimeSeriesError): ...
class DuplicateAssociationIdError(TimeSeriesError): ...
class InvalidParameterError(TimeSeriesError): ...
class IntegrityError(TimeSeriesError): ...
class ReadOnlyStoreError(TimeSeriesError): ...
class IoError(TimeSeriesError): ...
class ConnectionError(TimeSeriesError): ...
class IncompatibleFormatError(TimeSeriesError): ...
class StorageError(TimeSeriesError): ...
class StoreExistsError(TimeSeriesError): ...
class MismatchedArtifactError(TimeSeriesError): ...
class CatalogMigrationRequiredError(TimeSeriesError): ...
class CatalogTooNewError(TimeSeriesError): ...

# ---- Enums -----------------------------------------------------------------

@final
class TimeSeriesType:
    SingleTimeSeries: TimeSeriesType
    NonSequentialTimeSeries: TimeSeriesType
    PersistentTimeSeries: TimeSeriesType
    Deterministic: TimeSeriesType
    DeterministicSingleTimeSeries: TimeSeriesType
    Probabilistic: TimeSeriesType
    Scenarios: TimeSeriesType
    def __eq__(self, value: object) -> bool: ...
    def __int__(self) -> int: ...
    def __hash__(self) -> int: ...

@final
class OwnerCategory:
    Component: OwnerCategory
    SupplementalAttribute: OwnerCategory
    def __eq__(self, value: object) -> bool: ...
    def __int__(self) -> int: ...
    def __hash__(self) -> int: ...

class TimeSeriesMetadata(TypedDict):
    """One stored association row returned by the catalog lookup methods."""

    owner_id: int
    owner_type: str
    owner_category: OwnerCategoryName
    time_series_type: TimeSeriesTypeName
    name: str
    data_hash: str
    id: int
    initial_timestamp: str | None
    length: int | None
    resolution: str | None
    horizon: str | None
    interval: str | None
    count: int | None
    percentiles: list[float] | None
    element_type: str
    element_shape: list[int]
    timestamps: list[str] | None
    features: FeatureMap
    units: str | None
    quantity_kind: str | None
    unit_system: UnitSystemName | None
    time_reference: str | None
    component_field: str | None
    per_unit_of: str | None
    application_data: str | None

class TimeSeriesAddItem(TypedDict):
    """One item accepted by :meth:`Store.add_time_series_bulk`."""

    owner_id: int
    owner_type: str
    owner_category: OwnerCategory
    time_series: TimeSeriesData
    features: NotRequired[FeatureMap | None]

# ---- Time-series value types ----------------------------------------------
#
# Every value type carries the same eight descriptive attributes as keyword-only
# constructor arguments and read-only properties: `application_data`,
# `element_type`, `units`, `quantity_kind`, `unit_system`, `component_field`,
# `per_unit_of`, and `time_reference`. They describe the values without addressing them, so none is
# part of a series' identity, and `Store.add_time_series` does not take them --
# they belong to the object, which is what makes a read-then-re-add lossless.

@final
class SingleTimeSeries:
    def __init__(
        self,
        initial_timestamp: datetime,
        resolution: Period,
        data: NDArray[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,  # "natural_units" | "component_base"
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> None: ...
    @classmethod
    def from_timestamps(
        cls,
        timestamps: Sequence[datetime],
        data: NDArray[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> SingleTimeSeries: ...
    @classmethod
    def from_values(
        cls,
        initial_timestamp: datetime,
        resolution: Period,
        values: Sequence[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> SingleTimeSeries: ...
    @classmethod
    def from_arrow(
        cls,
        table: ArrowTable,
        *,
        name: str | None = None,
        resolution: Period | None = None,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> SingleTimeSeries: ...
    def decoded_values(self) -> list[Any] | None: ...
    @property
    def name(self) -> str: ...
    @property
    def initial_timestamp(self) -> datetime: ...
    @property
    def time_reference(self) -> str | None: ...
    @property
    def length(self) -> int: ...
    @property
    def resolution(self) -> str: ...
    @property
    def data(self) -> NDArray[Any]: ...
    @property
    def application_data(self) -> str | None: ...
    @property
    def element_type(self) -> str: ...
    @property
    def units(self) -> str | None: ...
    @property
    def quantity_kind(self) -> str | None: ...
    @property
    def unit_system(self) -> str | None: ...
    @property
    def component_field(self) -> str | None: ...
    @property
    def per_unit_of(self) -> str | None: ...
    @property
    def timestamps(self) -> list[datetime]: ...
    def to_arrow(self) -> ArrowTable: ...
    def __eq__(self, value: object) -> bool: ...
    def __len__(self) -> int: ...

@final
class NonSequentialTimeSeries:
    def __init__(
        self,
        timestamps: list[datetime],
        data: NDArray[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> None: ...
    @classmethod
    def from_values(
        cls,
        timestamps: list[datetime],
        values: Sequence[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> NonSequentialTimeSeries: ...
    def decoded_values(self) -> list[Any] | None: ...
    @property
    def name(self) -> str: ...
    @property
    def timestamps(self) -> list[datetime]: ...
    @property
    def time_reference(self) -> str | None: ...
    @property
    def length(self) -> int: ...
    @property
    def data(self) -> NDArray[Any]: ...
    @property
    def application_data(self) -> str | None: ...
    @property
    def element_type(self) -> str: ...
    @property
    def units(self) -> str | None: ...
    @property
    def quantity_kind(self) -> str | None: ...
    @property
    def unit_system(self) -> str | None: ...
    @property
    def component_field(self) -> str | None: ...
    @property
    def per_unit_of(self) -> str | None: ...
    @classmethod
    def from_arrow(
        cls,
        table: ArrowTable,
        *,
        name: str | None = None,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> NonSequentialTimeSeries: ...
    def to_arrow(self) -> ArrowTable: ...
    def __eq__(self, value: object) -> bool: ...
    def __len__(self) -> int: ...

@final
class PersistentTimeSeries:
    def __init__(
        self,
        timestamps: list[datetime],
        data: NDArray[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> None: ...
    @classmethod
    def from_values(
        cls,
        timestamps: list[datetime],
        values: Sequence[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> PersistentTimeSeries: ...
    def decoded_values(self) -> list[Any] | None: ...
    @property
    def name(self) -> str: ...
    @property
    def timestamps(self) -> list[datetime]: ...
    @property
    def time_reference(self) -> str | None: ...
    @property
    def length(self) -> int: ...
    @property
    def data(self) -> NDArray[Any]: ...
    @property
    def application_data(self) -> str | None: ...
    @property
    def element_type(self) -> str: ...
    @property
    def units(self) -> str | None: ...
    @property
    def quantity_kind(self) -> str | None: ...
    @property
    def unit_system(self) -> str | None: ...
    @property
    def component_field(self) -> str | None: ...
    @property
    def per_unit_of(self) -> str | None: ...
    def value_at(self, at: datetime) -> Any: ...
    def index_at(self, at: datetime) -> int: ...
    def breakpoint_at(self, at: datetime) -> datetime: ...
    @classmethod
    def from_arrow(
        cls,
        table: ArrowTable,
        *,
        name: str | None = None,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> PersistentTimeSeries: ...
    def to_arrow(self) -> ArrowTable: ...
    def __eq__(self, value: object) -> bool: ...
    def __len__(self) -> int: ...

@final
class Deterministic:
    def __init__(
        self,
        initial_timestamp: datetime,
        resolution: Period,
        horizon: Period,
        interval: Period,
        count: int,
        data: NDArray[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> None: ...
    @classmethod
    def from_values(
        cls,
        initial_timestamp: datetime,
        resolution: Period,
        horizon: Period,
        interval: Period,
        count: int,
        values: Sequence[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> Deterministic: ...
    def decoded_values(self) -> list[Any] | None: ...
    @property
    def name(self) -> str: ...
    @property
    def initial_timestamp(self) -> datetime: ...
    @property
    def time_reference(self) -> str | None: ...
    @property
    def resolution(self) -> str: ...
    @property
    def horizon(self) -> str: ...
    @property
    def interval(self) -> str: ...
    @property
    def count(self) -> int: ...
    @property
    def data(self) -> NDArray[Any]: ...
    @property
    def application_data(self) -> str | None: ...
    @property
    def element_type(self) -> str: ...
    @property
    def units(self) -> str | None: ...
    @property
    def quantity_kind(self) -> str | None: ...
    @property
    def unit_system(self) -> str | None: ...
    @property
    def component_field(self) -> str | None: ...
    @property
    def per_unit_of(self) -> str | None: ...
    def to_arrow_windows(self) -> dict[datetime, ArrowTable]: ...
    def __eq__(self, value: object) -> bool: ...
    def __len__(self) -> int: ...

@final
class Probabilistic:
    def __init__(
        self,
        initial_timestamp: datetime,
        resolution: Period,
        horizon: Period,
        interval: Period,
        count: int,
        percentiles: list[float],
        data: NDArray[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> None: ...
    @classmethod
    def from_values(
        cls,
        initial_timestamp: datetime,
        resolution: Period,
        horizon: Period,
        interval: Period,
        count: int,
        percentiles: list[float],
        values: Sequence[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> Probabilistic: ...
    def decoded_values(self) -> list[Any] | None: ...
    @property
    def name(self) -> str: ...
    @property
    def initial_timestamp(self) -> datetime: ...
    @property
    def time_reference(self) -> str | None: ...
    @property
    def resolution(self) -> str: ...
    @property
    def horizon(self) -> str: ...
    @property
    def interval(self) -> str: ...
    @property
    def count(self) -> int: ...
    @property
    def percentiles(self) -> list[float]: ...
    @property
    def data(self) -> NDArray[Any]: ...
    @property
    def application_data(self) -> str | None: ...
    @property
    def element_type(self) -> str: ...
    @property
    def units(self) -> str | None: ...
    @property
    def quantity_kind(self) -> str | None: ...
    @property
    def unit_system(self) -> str | None: ...
    @property
    def component_field(self) -> str | None: ...
    @property
    def per_unit_of(self) -> str | None: ...
    def __eq__(self, value: object) -> bool: ...
    def __len__(self) -> int: ...

@final
class Scenarios:
    def __init__(
        self,
        initial_timestamp: datetime,
        resolution: Period,
        horizon: Period,
        interval: Period,
        count: int,
        data: NDArray[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> None: ...
    @classmethod
    def from_values(
        cls,
        initial_timestamp: datetime,
        resolution: Period,
        horizon: Period,
        interval: Period,
        count: int,
        scenario_count: int,
        values: Sequence[Any],
        name: str,
        *,
        application_data: str | None = None,
        element_type: str | None = None,
        units: str | None = None,
        quantity_kind: str | None = None,
        unit_system: str | None = None,
        component_field: str | None = None,
        per_unit_of: str | None = None,
        time_reference: str | None = None,
    ) -> Scenarios: ...
    def decoded_values(self) -> list[Any] | None: ...
    @property
    def name(self) -> str: ...
    @property
    def initial_timestamp(self) -> datetime: ...
    @property
    def time_reference(self) -> str | None: ...
    @property
    def resolution(self) -> str: ...
    @property
    def horizon(self) -> str: ...
    @property
    def interval(self) -> str: ...
    @property
    def count(self) -> int: ...
    @property
    def scenario_count(self) -> int: ...
    @property
    def data(self) -> NDArray[Any]: ...
    @property
    def application_data(self) -> str | None: ...
    @property
    def element_type(self) -> str: ...
    @property
    def units(self) -> str | None: ...
    @property
    def quantity_kind(self) -> str | None: ...
    @property
    def unit_system(self) -> str | None: ...
    @property
    def component_field(self) -> str | None: ...
    @property
    def per_unit_of(self) -> str | None: ...
    def __eq__(self, value: object) -> bool: ...
    def __len__(self) -> int: ...

# ---- Associations ----------------------------------------------------------

@final
class SupplementalAttributeAssociation:
    def __init__(
        self,
        component_id: int,
        component_type: str,
        attribute_id: int,
        attribute_type: str,
    ) -> None: ...
    @property
    def component_id(self) -> int: ...
    @property
    def component_type(self) -> str: ...
    @property
    def attribute_id(self) -> int: ...
    @property
    def attribute_type(self) -> str: ...
    @property
    def id(self) -> int | None: ...
    def __eq__(self, value: object) -> bool: ...
    def __hash__(self) -> int: ...

@final
class ParentChildAssociation:
    def __init__(
        self,
        parent_id: int,
        parent_type: str,
        child_id: int,
        child_type: str,
    ) -> None: ...
    @property
    def parent_id(self) -> int: ...
    @property
    def parent_type(self) -> str: ...
    @property
    def child_id(self) -> int: ...
    @property
    def child_type(self) -> str: ...
    @property
    def id(self) -> int | None: ...
    def __eq__(self, value: object) -> bool: ...
    def __hash__(self) -> int: ...

# ---- Readers ---------------------------------------------------------------

class StaticReaderGrid(TypedDict):
    time_series_type: StaticTimeSeriesTypeName
    initial_timestamp: str
    resolution: str | None
    length: int
    time_reference: str | None

class StaticReaderGroup(TypedDict):
    dtype: DtypeName
    element_type: str
    element_shape: list[int]
    ids: list[int]

class ForecastReaderTimeline(TypedDict):
    initial_timestamp: str
    resolution: str
    interval: str
    count: int
    time_series_type: TimeSeriesTypeName
    time_reference: str | None

@final
class StaticReader:
    def grid(self) -> StaticReaderGrid: ...
    def groups(self) -> list[StaticReaderGroup]: ...
    def timestamps(self) -> list[datetime]: ...
    def group_values(self, index: int) -> NDArray[Any]: ...

@final
class ForecastReader:
    def timeline(self) -> ForecastReaderTimeline: ...
    def entries(self) -> list[int]: ...
    def timestamps(self) -> list[datetime]: ...
    def entry_values(self, index: int) -> NDArray[Any]: ...
    def num_slots(self) -> int: ...
    def entry_slot(self, index: int) -> int: ...

@final
class Transaction:
    """Context manager returned by `Store.transaction()`.

    Commits on a clean exit and rolls back if the block raises. Never suppresses
    the exception that caused the unwind.
    """

    def __enter__(self) -> Store: ...
    def __exit__(
        self,
        exc_type: object | None = None,
        exc_value: object | None = None,
        traceback: object | None = None,
    ) -> bool: ...

# ---- Store -----------------------------------------------------------------

@final
class Store:
    @classmethod
    def create(
        cls,
        path: str | None = None,
        *,
        in_memory: bool = False,
        compression: str = "deflate",
        compression_level: int = 3,
        shuffle: bool = True,
        catalog: str | None = None,
        overwrite: bool = False,
    ) -> Store: ...
    @classmethod
    def open(
        cls, path: str, *, read_only: bool = False, catalog: str = "attached"
    ) -> Store: ...
    @classmethod
    def open_copy(
        cls, src: str, dest: str, *, catalog: str = "attached"
    ) -> Store: ...
    @classmethod
    def open_without_catalog(
        cls, path: str, *, catalog: str = "attached"
    ) -> Store: ...
    @property
    def read_only(self) -> bool: ...
    @property
    def catalog(self) -> str: ...
    @property
    def write_buffer_bytes(self) -> int: ...
    @write_buffer_bytes.setter
    def write_buffer_bytes(self, bytes: int) -> None: ...
    def close(self) -> None: ...
    def show(self, *, file: Any = None) -> None: ...
    def __enter__(self) -> Store: ...
    def __exit__(
        self,
        exc_type: type[BaseException] | None = None,
        exc_value: BaseException | None = None,
        traceback: TracebackType | None = None,
    ) -> bool: ...

    # -- writes --
    def add_time_series(
        self,
        owner_id: int,
        owner_type: str,
        owner_category: OwnerCategory,
        time_series: TimeSeriesData,
        *,
        features: FeatureMap | None = None,
    ) -> int: ...
    def add_time_series_bulk(self, items: list[TimeSeriesAddItem]) -> list[int]: ...
    def get_metadata_by_id(self, id: int) -> TimeSeriesMetadata | None: ...
    def list_metadata_by_ids(self, ids: list[int]) -> list[TimeSeriesMetadata]: ...
    def association_exists(self, id: int) -> bool: ...
    def has_exact_time_series(
        self,
        *,
        owner_id: int,
        owner_category: OwnerCategory,
        name: str,
        time_series_type: TimeSeriesType | str,
        resolution: Period | None,
        interval: Period | None,
        features: FeatureMap,
    ) -> bool: ...
    def read_by_ids(
        self,
        ids: list[int],
        *,
        start_time: datetime | None = None,
        len: int | None = None,
        count: int | None = None,
    ) -> list[TimeSeriesData]: ...
    def read_by_ids_range(
        self, ids: list[int], time_range: tuple[datetime, datetime]
    ) -> list[TimeSeriesData]: ...
    def read_by_id(
        self,
        id: int,
        *,
        start_time: datetime | None = None,
        len: int | None = None,
        count: int | None = None,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
    ) -> TimeSeriesData: ...
    def transform_single_time_series(
        self,
        horizon: Period,
        interval: Period,
        *,
        owner_category: OwnerCategory | None = None,
        resolution: Period | None = None,
    ) -> int: ...
    def remove_by_ids(
        self,
        ids: list[int],
        *,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
    ) -> int: ...
    def remove_by_filter(
        self,
        *,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
        owner_type: str | None = None,
        time_series_type: TimeSeriesType | None = None,
        name: str | None = None,
        name_glob: str | None = None,
        component_field: str | None = None,
        zoneless: bool | None = None,
        resolution: Period | None = None,
        interval: Period | None = None,
        initial_timestamp: datetime | None = None,
        length: int | None = None,
        features: dict[str, int | float | bool | str] | None = None,
        features_exact: bool = False,
    ) -> int: ...
    def clear_time_series(
        self,
        *,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
    ) -> int: ...
    def replace_owner(
        self,
        old_owner: int,
        new_owner: int,
        owner_category: OwnerCategory,
    ) -> int: ...
    def copy_time_series(
        self,
        src: int,
        dst_owner_id: int,
        dst_owner_type: str,
        *,
        new_name: str | None = None,
    ) -> int: ...
    def persist_to(self, path: str) -> None: ...
    def export_sqlite(
        self,
        path: str,
        *,
        table_prefix: str = "",
        time_range: tuple[datetime, datetime] | None = None,
        include_derived: bool = False,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
        owner_type: str | None = None,
        time_series_type: TimeSeriesType | None = None,
        name: str | None = None,
        name_glob: str | None = None,
        component_field: str | None = None,
        zoneless: bool | None = None,
        resolution: Period | None = None,
        interval: Period | None = None,
        initial_timestamp: datetime | None = None,
        length: int | None = None,
        features: dict[str, int | float | bool | str] | None = None,
        features_exact: bool = False,
    ) -> list[dict[str, Any]]: ...
    def import_sqlite(
        self, path: str, *, table_prefix: str = "", skip_checksum: bool = False
    ) -> list[int]: ...
    def persist_arrays_to(self, path: str) -> None: ...
    def persist_catalog(self) -> None: ...
    def compact(self) -> dict[str, Any]: ...
    def flush(self) -> None: ...

    # -- transactions --
    def begin_transaction(self) -> None: ...
    def commit_transaction(self) -> None: ...
    def rollback_transaction(self) -> None: ...
    @property
    def in_transaction(self) -> bool: ...
    def transaction(self) -> Transaction: ...

    # -- reads --
    #
    # A series is addressed by its catalog association id. `list_metadata` is
    # the identify half, and its rows carry the `id` these take.
    def get_array_by_hash(self, data_hash: str) -> NDArray[Any]: ...
    def count_array_references(self, data_hash: str) -> dict[str, Any]: ...

    # -- readers --
    def build_static_reader(
        self,
        resolution: Period | None = None,
        *,
        window_start: datetime | None = None,
        window_length: int | None = None,
        time_series_type: TimeSeriesType | str | None = None,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
        owner_type: str | None = None,
        name: str | None = None,
        name_glob: str | None = None,
        component_field: str | None = None,
        zoneless: bool | None = None,
        initial_timestamp: datetime | None = None,
        length: int | None = None,
        features: dict[str, int | float | bool | str] | None = None,
        features_exact: bool = False,
    ) -> StaticReader: ...
    def static_read(self, reader: StaticReader, when: datetime) -> None: ...
    def build_forecast_reader(
        self,
        time_series_type: TimeSeriesType,
        resolution: Period,
        *,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
        owner_type: str | None = None,
        name: str | None = None,
        name_glob: str | None = None,
        component_field: str | None = None,
        zoneless: bool | None = None,
        initial_timestamp: datetime | None = None,
        length: int | None = None,
        interval: Period | None = None,
        features: dict[str, int | float | bool | str] | None = None,
        features_exact: bool = False,
    ) -> ForecastReader: ...
    def forecast_read(self, reader: ForecastReader, when: datetime) -> None: ...

    # -- listing / discovery --
    #
    # `list_metadata` is the identify half of the surface: each row says
    # which series it is and carries the `id` that addresses it. It
    # replaced the three key-shaped listings, which were this one query
    # projected differently.
    def list_metadata(
        self,
        *,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
        owner_type: str | None = None,
        time_series_type: TimeSeriesType | None = None,
        name: str | None = None,
        name_glob: str | None = None,
        component_field: str | None = None,
        zoneless: bool | None = None,
        resolution: Period | None = None,
        interval: Period | None = None,
        initial_timestamp: datetime | None = None,
        length: int | None = None,
        features: dict[str, int | float | bool | str] | None = None,
        features_exact: bool = False,
    ) -> list[TimeSeriesMetadata]: ...
    def list_names(
        self,
        *,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
        owner_type: str | None = None,
        time_series_type: TimeSeriesType | None = None,
        name: str | None = None,
        name_glob: str | None = None,
        component_field: str | None = None,
        zoneless: bool | None = None,
        resolution: Period | None = None,
        interval: Period | None = None,
        initial_timestamp: datetime | None = None,
        length: int | None = None,
        features: dict[str, int | float | bool | str] | None = None,
        features_exact: bool = False,
    ) -> list[str]: ...
    def list_owner_types(
        self,
        *,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
        owner_type: str | None = None,
        time_series_type: TimeSeriesType | None = None,
        name: str | None = None,
        name_glob: str | None = None,
        component_field: str | None = None,
        zoneless: bool | None = None,
        resolution: Period | None = None,
        interval: Period | None = None,
        initial_timestamp: datetime | None = None,
        length: int | None = None,
        features: dict[str, int | float | bool | str] | None = None,
        features_exact: bool = False,
    ) -> list[str]: ...
    def has_any_time_series(
        self,
        *,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
        owner_type: str | None = None,
        time_series_type: TimeSeriesType | None = None,
        name: str | None = None,
        name_glob: str | None = None,
        component_field: str | None = None,
        zoneless: bool | None = None,
        resolution: Period | None = None,
        interval: Period | None = None,
        initial_timestamp: datetime | None = None,
        length: int | None = None,
        features: dict[str, int | float | bool | str] | None = None,
        features_exact: bool = False,
    ) -> bool: ...
    def is_empty(self) -> bool: ...
    def get_resolutions(
        self, time_series_type: TimeSeriesType | None = None
    ) -> list[str]: ...
    def get_intervals(
        self, time_series_type: TimeSeriesType | None = None
    ) -> list[str]: ...
    def list_owner_ids(
        self,
        owner_category: OwnerCategory,
        *,
        time_series_type: TimeSeriesType | None = None,
        resolution: Period | None = None,
    ) -> list[int]: ...
    def get_forecast_parameters(
        self,
        *,
        resolution: Period | None = None,
        interval: Period | None = None,
    ) -> dict[str, Any]: ...
    def get_compression(self) -> dict[str, Any]: ...
    def get_time_series_counts(self) -> dict[str, Any]: ...
    def counts_by_type(self) -> dict[str, int]: ...
    def time_series_count_summary(self) -> list[TimeSeriesCountSummaryRow]: ...
    def num_distinct_arrays(self) -> int: ...
    def time_series_counts_detailed(self) -> dict[str, Any]: ...
    def static_summary(self) -> list[dict[str, Any]]: ...
    def forecast_summary(self) -> list[dict[str, Any]]: ...
    def check_static_consistency(
        self, resolution: Period | None = None
    ) -> list[dict[str, Any]]: ...
    def verify_integrity(self) -> dict[str, Any]: ...

    # -- supplemental-attribute associations --
    def add_supplemental_attribute_association(
        self, association: SupplementalAttributeAssociation
    ) -> int: ...
    def add_supplemental_attribute_associations(
        self, associations: list[SupplementalAttributeAssociation]
    ) -> list[int]: ...
    def has_supplemental_attribute_association(
        self,
        *,
        component_id: int | None = None,
        component_types: list[str] | None = None,
        attribute_id: int | None = None,
        attribute_types: list[str] | None = None,
    ) -> bool: ...
    def list_supplemental_attribute_associations(
        self,
        *,
        component_id: int | None = None,
        component_types: list[str] | None = None,
        attribute_id: int | None = None,
        attribute_types: list[str] | None = None,
    ) -> list[SupplementalAttributeAssociation]: ...
    def list_supplemental_attribute_ids(
        self,
        *,
        component_id: int | None = None,
        component_types: list[str] | None = None,
        attribute_id: int | None = None,
        attribute_types: list[str] | None = None,
    ) -> list[int]: ...
    def list_components_with_attributes(
        self,
        *,
        component_id: int | None = None,
        component_types: list[str] | None = None,
        attribute_id: int | None = None,
        attribute_types: list[str] | None = None,
    ) -> list[int]: ...
    def remove_supplemental_attribute_associations(
        self,
        *,
        component_id: int | None = None,
        component_types: list[str] | None = None,
        attribute_id: int | None = None,
        attribute_types: list[str] | None = None,
    ) -> int: ...
    def replace_supplemental_attribute_component_id(
        self, old_id: int, new_id: int
    ) -> int: ...
    def count_supplemental_attribute_associations(
        self,
        *,
        component_id: int | None = None,
        component_types: list[str] | None = None,
        attribute_id: int | None = None,
        attribute_types: list[str] | None = None,
    ) -> int: ...
    def count_supplemental_attributes(
        self,
        *,
        component_id: int | None = None,
        component_types: list[str] | None = None,
        attribute_id: int | None = None,
        attribute_types: list[str] | None = None,
    ) -> int: ...
    def count_components_with_attributes(
        self,
        *,
        component_id: int | None = None,
        component_types: list[str] | None = None,
        attribute_id: int | None = None,
        attribute_types: list[str] | None = None,
    ) -> int: ...
    def supplemental_attribute_counts_by_type(self) -> list[tuple[str, int]]: ...
    def supplemental_attribute_summary(self) -> list[dict[str, Any]]: ...

    # -- parent/child associations --
    def add_parent_child_association(
        self, association: ParentChildAssociation
    ) -> int: ...
    def add_parent_child_associations(
        self, associations: list[ParentChildAssociation]
    ) -> list[int]: ...
    def has_parent_child_association(
        self,
        *,
        parent_id: int | None = None,
        parent_types: list[str] | None = None,
        child_id: int | None = None,
        child_types: list[str] | None = None,
    ) -> bool: ...
    def list_parent_child_associations(
        self,
        *,
        parent_id: int | None = None,
        parent_types: list[str] | None = None,
        child_id: int | None = None,
        child_types: list[str] | None = None,
    ) -> list[ParentChildAssociation]: ...
    def list_children(
        self,
        *,
        parent_id: int | None = None,
        parent_types: list[str] | None = None,
        child_id: int | None = None,
        child_types: list[str] | None = None,
    ) -> list[int]: ...
    def list_parents(
        self,
        *,
        parent_id: int | None = None,
        parent_types: list[str] | None = None,
        child_id: int | None = None,
        child_types: list[str] | None = None,
    ) -> list[int]: ...
    def remove_parent_child_associations(
        self,
        *,
        parent_id: int | None = None,
        parent_types: list[str] | None = None,
        child_id: int | None = None,
        child_types: list[str] | None = None,
    ) -> int: ...
    def replace_parent_child_component_id(self, old_id: int, new_id: int) -> int: ...
    def count_parent_child_associations(
        self,
        *,
        parent_id: int | None = None,
        parent_types: list[str] | None = None,
        child_id: int | None = None,
        child_types: list[str] | None = None,
    ) -> int: ...

    # ---- Store attributes --------------------------------------------------

    def set_store_attribute(self, key: str, value: str) -> None: ...
    def get_store_attribute(self, key: str) -> str | None: ...
    def list_store_attributes(self) -> dict[str, str]: ...
    def remove_store_attribute(self, key: str) -> bool: ...

    # ---- OpenAPI-row association serde -------------------------------------

    def export_time_series_associations_openapi(
        self,
        *,
        owner_id: int | None = None,
        owner_category: OwnerCategory | None = None,
        owner_type: str | None = None,
        time_series_type: TimeSeriesType | None = None,
        name: str | None = None,
        name_glob: str | None = None,
        component_field: str | None = None,
        zoneless: bool | None = None,
        resolution: Period | None = None,
        interval: Period | None = None,
        initial_timestamp: datetime | None = None,
        length: int | None = None,
        features: dict[str, int | float | bool | str] | None = None,
        features_exact: bool = False,
    ) -> str: ...
    def import_time_series_associations_openapi(self, json: str) -> int: ...
    def export_supplemental_attribute_associations_openapi(self) -> str: ...
    def import_supplemental_attribute_associations_openapi(self, json: str) -> int: ...

def init_tracing(filter: str) -> None: ...
def decode_element_values(
    data: Any,
    element_type: str,
    leading_dims: int = 1,
) -> list[Any] | None: ...
def encode_element_values(
    values: Sequence[Any],
    element_type: str,
    leading_dims: Sequence[int] | None = None,
) -> Any: ...
