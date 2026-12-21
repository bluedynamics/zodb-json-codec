"""Every reader applies the same rule to dicts with a marker key plus other keys (#74).

A dict with more than one key is a marker only as the ``@cls`` family or as
``{"@dt"|"@time", "@tz"}`` (see "Marker Priority" in the JSON format reference).
Any other dict is a plain dict, whatever its keys. The codec never writes such
a dict, but application data can contain one, and ``pickle_to_dict`` and the
PG decoders pass it through unchanged.
"""

from collections import OrderedDict
from datetime import date
from datetime import datetime
from datetime import time

import io
import json
import pickle
import pytest
import zodb_json_codec
import zoneinfo


def read_json(value):
    """json_to_pickle: the JSON reader."""
    return pickle.loads(zodb_json_codec.json_to_pickle(json.dumps(value)))


def read_dict(value):
    """dict_to_pickle: the direct dict encoder."""
    return pickle.loads(zodb_json_codec.dict_to_pickle(value))


def read_pickle_value(value):
    """dict_to_pickle on @reduce content: the PickleValue dict path."""
    ordered_dict = {
        "@reduce": {
            "callable": {"@cls": ["collections", "OrderedDict"]},
            "args": {"@t": []},
            "items": [["k", value]],
        }
    }
    return pickle.loads(zodb_json_codec.dict_to_pickle(ordered_dict))["k"]


READERS = [
    pytest.param(read_json, id="json"),
    pytest.param(read_dict, id="dict"),
    pytest.param(read_pickle_value, id="pickle_value"),
]

ZRH = {"zoneinfo": "Europe/Zurich"}

# Marker key with a value that would decode as that marker, plus a key of its own.
NOT_MARKERS = [
    pytest.param({"@t": [1, 2], "note": "keep me"}, id="t"),
    pytest.param({"@b": "AAE=", "note": "keep me"}, id="b"),
    pytest.param({"@bi": "123456789012345678901234567890", "note": "keep me"}, id="bi"),
    pytest.param({"@d": [[1, "a"]], "note": "keep me"}, id="d"),
    pytest.param({"@set": [1, 2], "note": "keep me"}, id="set"),
    pytest.param({"@fset": [1, 2], "note": "keep me"}, id="fset"),
    pytest.param({"@ref": "0000000000000001", "note": "keep me"}, id="ref"),
    pytest.param({"@pkl": "SwE=", "note": "keep me"}, id="pkl"),
    pytest.param(
        {"@reduce": {"callable": "x", "args": [1]}, "note": "keep me"}, id="reduce"
    ),
    pytest.param({"@ns": "YQBi", "note": "keep me"}, id="ns"),
    pytest.param({"@inst": {"x": 1}, "note": "keep me"}, id="inst"),
    pytest.param({"@dt": "2025-01-01T00:00:00", "note": "keep me"}, id="dt"),
    pytest.param({"@date": "2025-01-01", "note": "keep me"}, id="date"),
    pytest.param({"@time": "12:30:00", "note": "keep me"}, id="time"),
    pytest.param({"@td": [1, 0, 0], "note": "keep me"}, id="td"),
    pytest.param({"@dec": "1.5", "note": "keep me"}, id="dec"),
    pytest.param(
        {"@uuid": "12345678-1234-5678-1234-567812345678", "note": "keep me"},
        id="uuid",
    ),
    pytest.param({"@date": "Zurich", "note": "keep me"}, id="date-unparsable"),
    pytest.param(
        {"@date": "2025-01-01", "@dec": "1.5", "@t": [1], "note": "keep me"},
        id="several-markers",
    ),
    pytest.param({"@dt": 5, "@tz": ZRH}, id="dt-tz-not-a-string"),
    pytest.param({"@date": "2025-01-01", "@tz": ZRH}, id="date-tz"),
    pytest.param(
        {"@cls": ["m", "C"], "@s": {}, "a": 1, "b": 2, "c": 3, "d": 4},
        id="cls-more-than-five-keys",
    ),
]


@pytest.mark.parametrize("read", READERS)
@pytest.mark.parametrize("value", NOT_MARKERS)
def test_multi_key_dict_outside_the_marker_forms_is_a_plain_dict(value, read):
    assert read(value) == value


MARKERS = [
    pytest.param({"@date": "2025-01-01"}, date(2025, 1, 1), id="single-key"),
    pytest.param(
        {"@dt": "2025-07-01T12:30:00", "@tz": ZRH},
        datetime(2025, 7, 1, 12, 30, tzinfo=zoneinfo.ZoneInfo("Europe/Zurich")),
        id="dt-tz",
    ),
    pytest.param(
        {"@time": "12:30:00", "@tz": ZRH},
        time(12, 30, tzinfo=zoneinfo.ZoneInfo("Europe/Zurich")),
        id="time-tz",
    ),
]


@pytest.mark.parametrize("read", READERS)
@pytest.mark.parametrize("value, expected", MARKERS)
def test_marker_forms_still_decode(value, expected, read):
    restored = read(value)
    assert type(restored) is type(expected)
    assert restored == expected
    assert getattr(restored, "tzinfo", None) == getattr(expected, "tzinfo", None)


def store_and_load(state):
    """The zodb-pgjsonb round trip: pickle to PG JSON, JSON back to pickle."""
    record = pickle.dumps(("m", "C"), protocol=3) + pickle.dumps(state, protocol=3)
    _, _, pg_json, _ = zodb_json_codec.decode_zodb_record_for_pg_json(record)
    data = zodb_json_codec.encode_zodb_record(
        {"@cls": ["m", "C"], "@s": json.loads(pg_json)}
    )
    unpickler = pickle.Unpickler(io.BytesIO(data))
    unpickler.load()
    return unpickler.load()


@pytest.mark.parametrize(
    "value",
    [
        pytest.param({"@date": "2025-01-01", "note": "keep me"}, id="date"),
        pytest.param({"@date": "Zurich", "note": "keep me"}, id="date-unparsable"),
        pytest.param({"@t": [1, 2], "note": "keep me"}, id="t"),
    ],
)
def test_application_dict_survives_the_pg_round_trip(value):
    state = {"attr": value, "ordered": OrderedDict(k=value), "listed": [value]}
    restored = store_and_load(state)
    assert restored["attr"] == value
    assert restored["ordered"] == OrderedDict(k=value)
    assert restored["listed"] == [value]
