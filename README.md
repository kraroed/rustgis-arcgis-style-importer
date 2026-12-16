# ArcGIS Style Importer for RustGIS

A standalone RustGIS process plugin for importing ArcGIS Pro style libraries into RustGIS's native style library format.

## Use
1. Choose an ArcGIS Pro `.stylx` file with the source-file picker.
2. Choose where to save the native RustGIS `.rgisstyle` file with Save As.
3. Run **Import ArcGIS Style Library**. The result reports imported and skipped symbol counts.

The source file is opened read-only. No QGIS installation, geodatabase tools, or companion export files are required.

## Format support
- **ArcGIS Pro `.stylx`:** supported. The importer reads the SQLite style database and translates supported point, line, and polygon symbols to native RustGIS single-symbol styles.
- **Legacy ArcMap `.style`:** not yet supported. It uses a different binary format and is not treated as a `.stylx` file.

Complex ArcGIS symbol layers may be simplified. Items that cannot be represented are skipped and counted.

## Install
Download the platform-specific `.rgplugin` from [GitHub Releases](https://github.com/kraroed/rustgis-arcgis-style-importer/releases) and install it in RustGIS using **Plugin Manager → Install From File**.

## Build
```sh
cargo test --all-targets
cargo build --release
```
Requires RustGIS 0.11.0 or newer. MIT license.
