#!/bin/bash
set -euo pipefail
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
adb="$HOME/Library/Application Support/MatePadCast/adb"

fail() {
    printf '%s\n' "$1" >&2
    exit 1
}

case "$(basename "$0")" in
    还原单应用尺寸.command) reset=1 ;;
    修正单应用字幕.command) reset=0 ;;
    *) fail "请双击「修正单应用字幕」或「还原单应用尺寸」。" ;;
esac

[[ -x "$adb" ]] || fail "找不到 MatePad 投屏工具所需的 adb。"
serial=$("$adb" -d get-serialno 2>/dev/null) || fail "请用 USB 连接一台 MatePad，在平板上允许本机调试后再试。"
[[ -n "$serial" && "$serial" != unknown ]] || fail "无法识别 USB 连接的 MatePad。"
tablet() {
    "$adb" -s "$serial" shell "$@" | tr -d '\r'
}

app_display() {
    tablet 'dumpsys display' | LC_ALL=C awk '
        /DisplayDeviceInfo[{]/ { cast = index($0, "DisplayDeviceInfo{\"CastPlusDisplay\"") > 0 }
        cast && /mCurrentLayerStack=/ { split($0, fields, "="); stack = fields[2]; cast = 0 }
        /mBaseDisplayInfo=DisplayInfo[{]"HwPCExplorer_AppModeDisplay", displayId / {
            split($0, fields, "displayId ")
            id = fields[2] + 0
            count++
        }
        END { if (count == 1 && id > 0 && stack == id) print id }
    '
}

[[ "$(tablet 'getprop ro.product.model')" == WGRR-W19 ]] || fail "此工具只适用于 WGRR-W19。"
display=$(app_display)
[[ "$display" =~ ^[1-9][0-9]*$ ]] || fail "请先在 MatePad 上开启「单应用投屏」，再运行此工具。"
base='Physical size: 1920x1080'
adjusted="$base"$'\nOverride size: 1920x1192'
current=$(tablet "wm size -d $display")
if (( reset )); then
    if [[ "$current" == "$base" ]]; then
        echo "当前已是原始尺寸 1920×1080。"
        exit 0
    fi
    [[ "$current" == "$adjusted" ]] || fail "当前尺寸与字幕修正值不同，已保留原设置。"
    size=reset
    expected="$base"
    message="单应用投屏已还原为 1920×1080。"
else
    if [[ "$current" == "$adjusted" ]]; then
        echo "单应用投屏已经是 1920×1192，无需重复调整。"
        exit 0
    fi
    [[ "$current" == "$base" && "$(tablet "wm density -d $display")" == 'Physical density: 320' ]] ||
        fail "需要原始的 1920×1080、320 dpi 单应用投屏。已保留当前设置。"
    tablet 'dumpsys activity activities' | LC_ALL=C awk -v id="$display" '
        /^Display #/ { active = ($2 == "#" id) }
        active && /mResumedActivity:.*com[.]phoenix[.]read\/com[.]dragon[.]read[.]component[.]shortvideo[.]impl[.]ShortSeriesActivity / { found = 1 }
        END { exit !found }
    ' || fail "此修正只适用于之前出现字幕截断的短剧应用，请先单独投屏该应用并打开短剧播放页。"
    size=1920x1192
    expected="$adjusted"
    message="已为底栏预留 112 像素。可以拔下 USB 线，继续无线投屏。"
fi

[[ "$(app_display)" == "$display" && "$(tablet "wm size -d $display")" == "$current" ]] ||
    fail "投屏状态已变化，请重新运行。"
tablet "wm size $size -d $display"
[[ "$(tablet "wm size -d $display")" == "$expected" ]] || fail "未能确认新的投屏尺寸，请检查连接。"
echo "$message"
