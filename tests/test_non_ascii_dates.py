"""A non-ASCII date string is a malformed date, not a Rust panic (#76).

The date parsers cut the string at fixed byte offsets. A multi-byte character
at one of them used to panic, which raises ``PanicException``, a
``BaseException`` that ``except Exception`` does not catch. Every reader now
raises ``ValueError``, as for any other malformed date string.
"""

import json
import pytest
import zodb_json_codec


def read_json(value):
    """json_to_pickle: the JSON reader."""
    return zodb_json_codec.json_to_pickle(json.dumps(value))


def read_dict(value):
    """dict_to_pickle: the direct dict encoder."""
    return zodb_json_codec.dict_to_pickle(value)


def read_record(value):
    """encode_zodb_record: the direct dict encoder as zodb-pgjsonb calls it."""
    return zodb_json_codec.encode_zodb_record({"@cls": ["m", "C"], "@s": {"v": value}})


def read_pickle_value(value):
    """dict_to_pickle on @reduce content: the PickleValue dict path."""
    ordered_dict = {
        "@reduce": {
            "callable": {"@cls": ["collections", "OrderedDict"]},
            "args": {"@t": []},
            "items": [["k", value]],
        }
    }
    return zodb_json_codec.dict_to_pickle(ordered_dict)


READERS = [
    pytest.param(read_json, id="json"),
    pytest.param(read_dict, id="dict"),
    pytest.param(read_record, id="record"),
    pytest.param(read_pickle_value, id="pickle_value"),
]

ZRH = {"pytz": ["Europe/Zurich"], "name": "Europe/Zurich"}

NON_ASCII = [
    pytest.param({"@dt": "2025-01-01T0é:00:00"}, id="dt"),
    pytest.param({"@dt": "2025-01-01T00:00:00+00:0é"}, id="dt-offset"),
    pytest.param({"@dt": "2025-01-01T0é:00:00", "@tz": ZRH}, id="dt-tz"),
    pytest.param({"@date": "202é-01-01"}, id="date"),
    pytest.param({"@time": "0é:00:00"}, id="time"),
    pytest.param({"@time": "12:00:00+00:0é"}, id="time-offset"),
    pytest.param({"@time": "défaut 12h", "@tz": ZRH}, id="time-tz"),
]


@pytest.mark.parametrize("reader", READERS)
@pytest.mark.parametrize("value", NON_ASCII)
def test_non_ascii_date_string_is_a_value_error(reader, value):
    with pytest.raises(ValueError, match="invalid pickle data"):
        reader(value)


@pytest.mark.parametrize("reader", READERS)
@pytest.mark.parametrize(
    "value",
    [
        pytest.param({"@dt": "2025-01-01T12:30:45.5+01:00"}, id="dt"),
        pytest.param({"@date": "2025-01-01"}, id="date"),
        pytest.param({"@time": "12:30:45.5"}, id="time"),
        pytest.param({"@time": "12:30:45", "@tz": ZRH}, id="time-tz"),
    ],
)
def test_ascii_date_strings_still_encode(reader, value):
    assert reader(value)
