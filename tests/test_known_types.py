"""Test known type handlers: Python types that get compact JSON markers.

These types are commonly stored as inline values in ZODB object state dicts.
Instead of generic @reduce JSON, they get human-readable, queryable forms.
"""

from datetime import date
from datetime import datetime
from datetime import time
from datetime import timedelta
from datetime import timezone
from decimal import Decimal

import io
import json
import pickle
import pytest
import pytz
import uuid
import zodb_json_codec
import zoneinfo


PYTZ_UTC_TZ = {"pytz": ["UTC"], "name": "UTC"}


def roundtrip_via_json(value):
    data = pickle.dumps(value, protocol=3)
    return pickle.loads(
        zodb_json_codec.json_to_pickle(zodb_json_codec.pickle_to_json(data))
    )


def roundtrip_via_dict(value):
    data = pickle.dumps(value, protocol=3)
    return pickle.loads(
        zodb_json_codec.dict_to_pickle(zodb_json_codec.pickle_to_dict(data))
    )


ROUNDTRIPS = [
    pytest.param(roundtrip_via_json, id="json"),
    pytest.param(roundtrip_via_dict, id="dict"),
]


class TestDatetime:
    def test_naive(self):
        dt = datetime(2025, 6, 15, 12, 30, 45)
        data = pickle.dumps(dt, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result == {"@dt": "2025-06-15T12:30:45"}

    def test_with_microseconds(self):
        dt = datetime(2025, 6, 15, 12, 30, 45, 123456)
        data = pickle.dumps(dt, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result == {"@dt": "2025-06-15T12:30:45.123456"}

    def test_roundtrip_naive(self):
        dt = datetime(2025, 6, 15, 12, 30, 45)
        data = pickle.dumps(dt, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == dt

    def test_roundtrip_with_microseconds(self):
        dt = datetime(2025, 6, 15, 12, 30, 45, 123456)
        data = pickle.dumps(dt, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == dt

    @pytest.mark.parametrize(
        "year",
        [1, 100, 255, 256, 1000, 2025, 9999],
    )
    def test_year_boundaries(self, year):
        dt = datetime(year, 1, 1)
        data = pickle.dumps(dt, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == dt

    def test_tz_stdlib_utc(self):
        dt = datetime(2025, 1, 1, tzinfo=timezone.utc)
        data = pickle.dumps(dt, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result == {"@dt": "2025-01-01T00:00:00+00:00"}

    def test_roundtrip_tz_stdlib_utc(self):
        dt = datetime(2025, 1, 1, tzinfo=timezone.utc)
        data = pickle.dumps(dt, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == dt

    def test_tz_stdlib_offset(self):
        tz = timezone(timedelta(hours=5, minutes=30))
        dt = datetime(2025, 1, 1, tzinfo=tz)
        data = pickle.dumps(dt, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result == {"@dt": "2025-01-01T00:00:00+05:30"}

    def test_roundtrip_tz_stdlib_offset(self):
        tz = timezone(timedelta(hours=5, minutes=30))
        dt = datetime(2025, 1, 1, tzinfo=tz)
        data = pickle.dumps(dt, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == dt

    def test_tz_negative_offset(self):
        tz = timezone(timedelta(hours=-5))
        dt = datetime(2025, 1, 1, tzinfo=tz)
        data = pickle.dumps(dt, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result == {"@dt": "2025-01-01T00:00:00-05:00"}

    def test_roundtrip_tz_negative_offset(self):
        tz = timezone(timedelta(hours=-5))
        dt = datetime(2025, 1, 1, tzinfo=tz)
        data = pickle.dumps(dt, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == dt

    def test_tz_pytz_named(self):
        tz = pytz.timezone("US/Eastern")
        dt = tz.localize(datetime(2025, 1, 1))
        data = pickle.dumps(dt, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result["@dt"] == "2025-01-01T00:00:00"
        assert "@tz" in result
        assert result["@tz"]["name"] == "US/Eastern"

    @pytest.mark.parametrize("roundtrip", ROUNDTRIPS)
    def test_roundtrip_tz_pytz_named(self, roundtrip):
        dt = pytz.timezone("US/Eastern").localize(datetime(2025, 1, 1))
        restored = roundtrip(dt)
        assert restored == dt
        assert restored.tzinfo is dt.tzinfo, f"tzinfo came back as {restored.tzinfo!r}"

    def test_tz_zoneinfo(self):
        dt = datetime(2025, 1, 1, tzinfo=zoneinfo.ZoneInfo("US/Eastern"))
        data = pickle.dumps(dt, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result["@dt"] == "2025-01-01T00:00:00"
        assert "@tz" in result
        assert result["@tz"]["zoneinfo"] == "US/Eastern"

    @pytest.mark.parametrize("roundtrip", ROUNDTRIPS)
    def test_roundtrip_tz_zoneinfo(self, roundtrip):
        dt = datetime(2025, 1, 1, tzinfo=zoneinfo.ZoneInfo("US/Eastern"))
        restored = roundtrip(dt)
        assert restored == dt
        assert restored.tzinfo is dt.tzinfo, f"tzinfo came back as {restored.tzinfo!r}"

    @pytest.mark.parametrize("value", ["2025-01-01T00:00:00", "draft"])
    def test_dict_with_dt_and_a_key_other_than_tz_stays_a_dict(self, value):
        data = {"@dt": value, "note": "keep me"}
        assert pickle.loads(zodb_json_codec.dict_to_pickle(data)) == data


class TestDate:
    def test_basic(self):
        d = date(2025, 6, 15)
        data = pickle.dumps(d, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result == {"@date": "2025-06-15"}

    def test_roundtrip(self):
        d = date(2025, 6, 15)
        data = pickle.dumps(d, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == d

    @pytest.mark.parametrize("year", [1, 100, 2025, 9999])
    def test_year_boundaries(self, year):
        d = date(year, 1, 1)
        data = pickle.dumps(d, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == d


class TestTime:
    def test_basic(self):
        t = time(12, 30, 45)
        data = pickle.dumps(t, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result == {"@time": "12:30:45"}

    def test_with_microseconds(self):
        t = time(12, 30, 45, 123456)
        data = pickle.dumps(t, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result == {"@time": "12:30:45.123456"}

    def test_roundtrip(self):
        t = time(12, 30, 45)
        data = pickle.dumps(t, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == t

    def test_roundtrip_with_microseconds(self):
        t = time(12, 30, 45, 123456)
        data = pickle.dumps(t, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == t

    def test_midnight(self):
        t = time(0, 0, 0)
        data = pickle.dumps(t, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == t

    @pytest.mark.parametrize("roundtrip", ROUNDTRIPS)
    @pytest.mark.parametrize(
        "tzinfo",
        [
            pytest.param(pytz.timezone("Europe/Zurich"), id="pytz"),
            pytest.param(zoneinfo.ZoneInfo("Europe/Zurich"), id="zoneinfo"),
        ],
    )
    def test_roundtrip_named_tz(self, tzinfo, roundtrip):
        t = time(12, 30, tzinfo=tzinfo)
        restored = roundtrip(t)
        assert isinstance(restored, time), f"came back as {restored!r}"
        assert restored.tzinfo is tzinfo, f"tzinfo came back as {restored.tzinfo!r}"
        assert restored == t


PYTZ_UTC_VALUES = [
    pytest.param(
        datetime(2025, 1, 1, 12, 30, tzinfo=pytz.utc),
        {"@dt": "2025-01-01T12:30:00+00:00", "@tz": PYTZ_UTC_TZ},
        id="datetime",
    ),
    pytest.param(
        time(12, 30, tzinfo=pytz.utc),
        {"@time": "12:30:00+00:00", "@tz": PYTZ_UTC_TZ},
        id="time",
    ),
]


class TestPytzUtc:
    @pytest.mark.parametrize("value, expected", PYTZ_UTC_VALUES)
    def test_keeps_offset_and_adds_pytz_marker(self, value, expected):
        data = pickle.dumps(value, protocol=3)
        assert json.loads(zodb_json_codec.pickle_to_json(data)) == expected
        assert zodb_json_codec.pickle_to_dict(data) == expected

    @pytest.mark.parametrize("roundtrip", ROUNDTRIPS)
    @pytest.mark.parametrize("value, expected", PYTZ_UTC_VALUES)
    def test_roundtrip_restores_pytz_utc(self, value, expected, roundtrip):
        restored = roundtrip(value)
        assert restored.tzinfo is pytz.utc, f"tzinfo came back as {restored.tzinfo!r}"
        assert restored == value

    @pytest.mark.parametrize("value, expected", PYTZ_UTC_VALUES)
    def test_marker_encodes_as_pytz_utc_call(self, value, expected):
        # pytz.UTC pickles as pytz._UTC(); pytz._p("UTC") would load the same
        # object, but is not the shape the original pickle had.
        utc_call = b"cpytz\n_UTC\n)R"
        from_json = zodb_json_codec.json_to_pickle(json.dumps(expected))
        from_dict = zodb_json_codec.dict_to_pickle(expected)
        assert utc_call in from_json, f"no pytz._UTC() call in {from_json!r}"
        assert utc_call in from_dict, f"no pytz._UTC() call in {from_dict!r}"

    @pytest.mark.parametrize("value, expected", PYTZ_UTC_VALUES)
    def test_p_call_with_utc_is_written_like_pytz_utc(self, value, expected):
        # 1.7.0 encodes the marker as pytz._p("UTC").
        data = pickle.dumps(value, protocol=3).replace(
            b"cpytz\n_UTC\nq\x02)R", b"cpytz\n_p\nq\x02X\x03\x00\x00\x00UTC\x85R"
        )
        assert b"cpytz\n_p\n" in data, f"no pytz._p() call in {data!r}"
        assert pickle.loads(data) == value

        record = pickle.dumps(("m", "C"), protocol=3) + data
        _, _, pg_json, _ = zodb_json_codec.decode_zodb_record_for_pg_json(record)
        assert json.loads(zodb_json_codec.pickle_to_json(data)) == expected
        assert zodb_json_codec.pickle_to_dict(data) == expected
        assert json.loads(pg_json) == expected

    @pytest.mark.parametrize("value, expected", PYTZ_UTC_VALUES)
    def test_json_is_stable_on_reencode(self, value, expected):
        data = zodb_json_codec.json_to_pickle(json.dumps(expected))
        assert json.loads(zodb_json_codec.pickle_to_json(data)) == expected

    @pytest.mark.parametrize(
        "legacy",
        [{"@dt": "2025-01-01T12:30:00+00:00"}, {"@time": "12:30:00+00:00"}],
        ids=["datetime", "time"],
    )
    def test_offset_without_marker_still_decodes_to_stdlib_utc(self, legacy):
        from_json = pickle.loads(zodb_json_codec.json_to_pickle(json.dumps(legacy)))
        from_dict = pickle.loads(zodb_json_codec.dict_to_pickle(legacy))
        assert from_json.tzinfo is timezone.utc, f"json path gave {from_json.tzinfo!r}"
        assert from_dict.tzinfo is timezone.utc, f"dict path gave {from_dict.tzinfo!r}"

    @pytest.mark.parametrize("value, expected", PYTZ_UTC_VALUES)
    def test_zodb_record_pg_paths(self, value, expected):
        record = pickle.dumps(("m", "C"), protocol=3) + pickle.dumps(
            {"v": value}, protocol=3
        )
        _, _, js, _ = zodb_json_codec.decode_zodb_record_for_pg_json(record)
        _, _, state, _ = zodb_json_codec.decode_zodb_record_for_pg(record)
        assert json.loads(js) == {"v": expected}
        assert state == {"v": expected}

        back = zodb_json_codec.encode_zodb_record({"@cls": ["m", "C"], "@s": state})
        unpickler = pickle.Unpickler(io.BytesIO(back))
        unpickler.load()
        restored = unpickler.load()["v"]
        assert restored.tzinfo is pytz.utc, f"tzinfo came back as {restored.tzinfo!r}"
        assert restored == value


class TestTimedelta:
    def test_basic(self):
        td = timedelta(days=7, seconds=3600, microseconds=500000)
        data = pickle.dumps(td, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result == {"@td": [7, 3600, 500000]}

    def test_roundtrip(self):
        td = timedelta(days=7, seconds=3600, microseconds=500000)
        data = pickle.dumps(td, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == td

    def test_negative(self):
        td = timedelta(days=-1)
        data = pickle.dumps(td, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == td

    def test_zero(self):
        td = timedelta()
        data = pickle.dumps(td, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == td


class TestDecimal:
    @pytest.mark.parametrize(
        "val",
        ["3.14159", "0", "-1.5", "1E+10", "Infinity", "-Infinity"],
    )
    def test_format(self, val):
        d = Decimal(val)
        data = pickle.dumps(d, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result == {"@dec": val}

    @pytest.mark.parametrize(
        "val",
        ["3.14159", "0", "-1.5", "1E+10", "Infinity", "-Infinity"],
    )
    def test_roundtrip(self, val):
        d = Decimal(val)
        data = pickle.dumps(d, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == d

    def test_nan_roundtrip(self):
        d = Decimal("NaN")
        data = pickle.dumps(d, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored.is_nan()


class TestUUID:
    def test_format(self):
        u = uuid.UUID("12345678-1234-5678-1234-567812345678")
        data = pickle.dumps(u, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert result == {"@uuid": "12345678-1234-5678-1234-567812345678"}

    def test_roundtrip(self):
        u = uuid.UUID("12345678-1234-5678-1234-567812345678")
        data = pickle.dumps(u, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == u

    def test_random_uuid_roundtrip(self):
        u = uuid.uuid4()
        data = pickle.dumps(u, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == u

    def test_max_uuid(self):
        """UUID with all bits set (tests BigInt handling)."""
        u = uuid.UUID("ffffffff-ffff-ffff-ffff-ffffffffffff")
        data = pickle.dumps(u, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        result = json.loads(json_str)
        assert result == {"@uuid": "ffffffff-ffff-ffff-ffff-ffffffffffff"}
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == u

    def test_nil_uuid(self):
        u = uuid.UUID("00000000-0000-0000-0000-000000000000")
        data = pickle.dumps(u, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == u


class TestSet:
    def test_format(self):
        """Protocol 3 sets use REDUCE, should decode to @set."""
        s = {1, 2, 3}
        data = pickle.dumps(s, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert "@set" in result
        assert sorted(result["@set"]) == [1, 2, 3]

    def test_roundtrip(self):
        s = {1, 2, 3}
        data = pickle.dumps(s, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == s

    def test_empty_set(self):
        s = set()
        data = pickle.dumps(s, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        result = json.loads(json_str)
        assert "@set" in result
        assert result["@set"] == []


class TestFrozenset:
    def test_format(self):
        s = frozenset([1, 2, 3])
        data = pickle.dumps(s, protocol=3)
        result = json.loads(zodb_json_codec.pickle_to_json(data))
        assert "@fset" in result
        assert sorted(result["@fset"]) == [1, 2, 3]

    def test_roundtrip(self):
        s = frozenset([1, 2, 3])
        data = pickle.dumps(s, protocol=3)
        json_str = zodb_json_codec.pickle_to_json(data)
        restored = pickle.loads(zodb_json_codec.json_to_pickle(json_str))
        assert restored == s
