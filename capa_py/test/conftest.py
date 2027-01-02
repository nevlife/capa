"""Every test process starts with no capa_edf device; test_edf.py's children get the real one."""

import os

import pytest

_DEVICE = os.environ.get("CAPA_EDF_DEVICE") or "/dev/capa_edf"
os.environ["CAPA_EDF_DEVICE"] = "/nonexistent/capa_edf"
os.environ["CAPA_EDF_DIR"] = "/nonexistent"


@pytest.fixture
def edf_device():
    return _DEVICE
