# Configuration file for the Sphinx documentation builder.

import re
from pathlib import Path

# -- Project information -----------------------------------------------------

project = "Cloudbrine Database Codec · zodb-json-codec"
html_title = project
copyright = "2024-2026, Klein & Partner KG"  # noqa: A001
author = "Jens Klein and contributors"

# Cargo.toml is the single source of the version (see RELEASE.md).
_cargo = (Path(__file__).parent.parent.parent / "Cargo.toml").read_text()
version = re.search(r'^version = "([^"]+)"', _cargo, re.M).group(1)
release = version

# -- General configuration ---------------------------------------------------

extensions = [
    "myst_parser",
    "sphinxcontrib.mermaid",
    "sphinx_design",
    "sphinx_copybutton",
]

myst_enable_extensions = [
    "deflist",
    "colon_fence",
    "fieldlist",
]

myst_fence_as_directive = ["mermaid"]

templates_path = ["_templates"]
exclude_patterns = []

# mermaid options
mermaid_output_format = "raw"
mermaid_use_local = "mermaid/mermaid.esm.min.mjs"

# -- Options for HTML output -------------------------------------------------

html_theme = "shibuya"
html_baseurl = "https://zodb-json-codec.cloudbrine.org/"

html_theme_options = {
    "logo_target": "/",
    "show_ai_links": False,
    "og_image_url": "https://zodb-json-codec.cloudbrine.org/_static/og-image.png",
    "accent_color": "orange",
    "color_mode": "dark",
    "dark_code": True,
    "nav_links": [
        {"title": "Cloudbrine", "url": "https://cloudbrine.org/"},
        {
            "title": "GitHub",
            "url": "https://github.com/bluedynamics/zodb-json-codec",
        },
        {
            "title": "PyPI",
            "url": "https://pypi.org/project/zodb-json-codec/",
        },
    ],
}

html_extra_path = ["llms.txt"]
html_static_path = ["_static"]
html_logo = "_static/logo-web.png"
html_favicon = "_static/favicon.ico"
