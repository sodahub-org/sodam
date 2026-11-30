#!/usr/bin/env bash
# 检查网上来的图片有没有被别的地方直接解码。
#
# 为什么要查：直接解一张很大的图会把内存吃光，app 会卡死甚至被杀掉。
# 所以网上下载的图片必须先交给 crates/sodam-core/src/decode.rs，那里会先
# 看一眼图片多大，太大的直接不要。clippy.toml 里列了几个"不许直接调用"的
# 函数，编译器会拦住想绕过它的人。
#
# 但 clippy 有个毛病：clippy.toml 里的函数名写错了（比如库升级后改名），
# 它不报错，那条规则就悄悄失效了，谁也不会发现。这个脚本专门抓这种情况：
# 造一个故意犯错的小程序，看 clippy 是不是真的每条都报警。
#
# 顺手再确认两件事：仓库配置里这条规则是"报错"级别；每个子项目都开了这条规则
# （新加的子项目最容易忘）。
#
# 用法：bash scripts/check-image-decode.sh
# 第一次跑要联网下载 image 库，会等一会儿。
set -euo pipefail
cd "$(dirname "$0")/.."

fail() {
    echo "错误：$1" >&2
    exit 1
}

# ---- 第一步：规则有没有被人悄悄关掉 ----
python3 - <<'PY'
import pathlib
import sys
import tomllib


def fail(message):
    print("错误：" + message, file=sys.stderr)
    sys.exit(1)


with open("Cargo.toml", "rb") as handle:
    workspace = tomllib.load(handle)
level = (
    workspace.get("workspace", {})
    .get("lints", {})
    .get("clippy", {})
    .get("disallowed_methods")
)
if level != "deny":
    fail(
        "Cargo.toml 里 disallowed_methods 不是 deny（现在是 "
        f"{level!r}）：规则配了也不会拦人"
    )

for manifest in sorted(pathlib.Path("crates").glob("*/Cargo.toml")):
    with open(manifest, "rb") as handle:
        crate = tomllib.load(handle)
    if crate.get("lints", {}).get("workspace") is not True:
        fail(f"{manifest} 没有写 [lints] workspace = true：这个子项目不受规则约束")
PY

# ---- 第二步：拿到主仓库用的 image 版本 ----
# 探针必须用同一份 image，不然验的不是主仓库真正在用的东西。
image_spec="$(python3 - <<'PY'
import tomllib


def show(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return repr(value)
    if isinstance(value, str):
        return '"' + value.replace('"', '\\"') + '"'
    if isinstance(value, list):
        return "[" + ", ".join(show(item) for item in value) + "]"
    if isinstance(value, dict):
        return "{ " + ", ".join(
            f"{key} = {show(item)}" for key, item in value.items()
        ) + " }"
    return '""'


with open("Cargo.toml", "rb") as handle:
    workspace = tomllib.load(handle)
with open("crates/sodam-core/Cargo.toml", "rb") as handle:
    crate = tomllib.load(handle)
spec = crate.get("dependencies", {}).get("image")
# `image.workspace = true` 表示用的是工作区里那份，要把那边的写法和
# 这里的 features 合并起来。
if isinstance(spec, dict) and spec.get("workspace") is True:
    base = workspace.get("workspace", {}).get("dependencies", {}).get("image")
    if isinstance(base, dict):
        merged = dict(base)
        base_features = list(base.get("features", []))
        for key, value in spec.items():
            if key == "workspace":
                continue
            if key == "features":
                merged["features"] = base_features + [
                    feature for feature in value if feature not in base_features
                ]
            else:
                merged[key] = value
        spec = merged
    else:
        spec = base
print(show(spec) if spec is not None else "")
PY
)"
[ -n "$image_spec" ] || fail "crates/sodam-core/Cargo.toml 里找不到 image 依赖"

# ---- 第三步：数一数一共禁了几个函数 ----
count="$(python3 - <<'PY'
import tomllib

with open("clippy.toml", "rb") as handle:
    config = tomllib.load(handle)
print(len(config.get("disallowed-methods", [])))
PY
)"
[ "$count" -gt 0 ] || fail "clippy.toml 里一条规则都没有"

# ---- 第四步：造个故意犯错的小程序，看 clippy 是不是真报警 ----
probe="$(mktemp -d)"
trap 'rm -rf "$probe"' EXIT

{
    echo '[package]'
    echo 'name = "decode-guard-probe"'
    echo 'version = "0.1.0"'
    echo 'edition = "2021"'
    echo ''
    echo '[dependencies]'
    printf 'image = %s\n' "$image_spec"
} >"$probe/Cargo.toml"
cp clippy.toml "$probe/clippy.toml"
mkdir -p "$probe/src"
cat >"$probe/src/lib.rs" <<'RUST'
// 这个文件的唯一用处是"故意犯错"：每条被禁的函数都调用一次。
// clippy 读完 clippy.toml，应该对每一行都报警一下。少报一条，就说明
// 那条规则的名字写错了、实际没生效。
// clippy 默认不检查这条，所以要在这里手动打开。
#![warn(clippy::disallowed_methods)]

pub fn banned_calls() {
    let _ = image::load_from_memory(&[]);
    let _ = image::load_from_memory_with_format(&[], image::ImageFormat::Png);
    let _ = image::load(std::io::Cursor::new(&[]), image::ImageFormat::Png);
    let _ = image::ImageReader::new(std::io::Cursor::new(&[])).decode();
    let _ = image::open("decode-guard-probe-missing");
    let _ = image::ImageReader::open("decode-guard-probe-missing");
}
RUST

cd "$probe"
status=0
# 不要颜色：日志干净，也方便下面按行数。
cargo clippy --color never >clippy.log 2>&1 || status=$?
cat clippy.log

# 只数 clippy 每条警告的主行，note、help 和代码片段里没有这句话。
hits="$(grep -cF 'use of a disallowed method' clippy.log || true)"
hits="${hits:-0}"

# 探针自己没跑起来（网断了、依赖找不到、语法写错）跟"规则没拦住"是两回事。
if [ "$status" -ne 0 ] && [ "$hits" -eq 0 ]; then
    fail "探针小程序自己没编译过（cargo 退出码 $status），先看上面日志，不是规则的问题"
fi
if [ "$hits" -ne "$count" ]; then
    fail "规则 $count 条，clippy 只报了 $hits 条。要么 clippy.toml 里某个函数名写错了（这条规则等于不存在），要么新加了规则但忘了在 scripts/check-image-decode.sh 的探针里补一行调用"
fi
echo "检查通过：$count 条规则都真的拦得住 ✅"
