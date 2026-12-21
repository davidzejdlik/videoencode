#!/usr/bin/env python3
"""Executable CLI entry point for videoencode."""

from __future__ import annotations

import sys

from videoencode.cli import main

if __name__ == "__main__":
    sys.exit(main())
