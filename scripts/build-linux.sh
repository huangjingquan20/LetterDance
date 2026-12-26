#!/usr/bin/env bash
# 兼容旧入口：Linux 打包逻辑在 packaging/linux/build-packages.sh。
exec bash "$(dirname "$0")/../packaging/linux/build-packages.sh" "$@"
