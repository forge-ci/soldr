#!/usr/bin/env python3
"""Build and verify Soldr's positive native target-run selection.

The nextest archive remains complete. Source classifications explain why every
integration module that touches real host facilities either runs once on the
canonical Linux host or needs native target replay. Only separate, positive
test/module replay selectors enter the target-run filter: classifying source
never implicitly selects a whole category binary.
"""

# pyright: strict

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any, NamedTuple, cast

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
# pylint: disable-next=wrong-import-position,wrong-import-order
from _ci_domain import TargetOs, parse_target_os  # noqa: E402
from _tools.targets import try_parse_target_triple  # noqa: E402

SCHEMA_VERSION = 2
SAFE_NAME = re.compile(r"^[A-Za-z0-9_-]+$")
SAFE_TEST = re.compile(r"^[A-Za-z0-9_:]+$")
SAFE_TARGET = re.compile(r"^[A-Za-z0-9_.-]+$")
MODULE_DECLARATION = re.compile(
    r"(?m)(?P<attrs>(?:^\s*#\[[^]]+\]\s*\n)*)"
    r"^\s*(?:pub\s+)?mod\s+(?P<name>[A-Za-z0-9_]+)\s*;"
)
TEST_DECLARATION = re.compile(
    r"(?m)(?P<attrs>(?:^\s*#\[[^]]+\]\s*\n)+)"
    r"^\s*(?:pub(?:\([^\n)]+\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+"
    r"(?P<name>[A-Za-z0-9_]+)\s*\("
)
TEST_ATTRIBUTE = re.compile(r"(?m)^\s*#\[(?:[A-Za-z0-9_]+::)?test(?:\([^]]*\))?\]")
ATTRIBUTE_LINE = re.compile(r"(?m)^\s*#\[(?P<body>[^]]+)\]\s*$")
PATH_ATTRIBUTE = re.compile(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]')
HOST_CFG = re.compile(
    r"cfg(?:_attr)?\s*\([^]]*(?:windows|unix|target_os|target_arch|target_env)"
)
HOST_CFG_TERM = re.compile(r"\b(?:windows|unix|target_os|target_arch|target_env)\b")


class ReplayDisposition(Enum):
    NATIVE_LINUX_ONCE = "native-linux-once"
    TARGET_REPLAY = "target-replay"


HOST_MARKERS = (
    "std::process::",
    "std::fs::",
    "std::os::",
    "Command::new(",
    "kernal_api::fs::Temporary",
    "kernal_api::fs::temporary_file(",
    "tokio::process::",
    "running_process::",
    "soldr_platform::fs::",
    "soldr_platform::host::",
    "soldr_platform::ipc::",
    "soldr_platform::process::",
)


@dataclass(frozen=True, order=True)
class SourceKey:
    """One classified test source: a whole binary or one module of it."""

    package: str
    binary: str
    module: str | None


@dataclass(frozen=True, order=True)
class CategoryBinary:
    package: str
    binary: str


@dataclass(frozen=True, order=True)
class InventoryTest:
    """One test discovered in the nextest archive inventory."""

    package: str
    binary: str
    name: str

    def test_id(self) -> str:
        return f"{self.package}::{self.binary}::{self.name}"


@dataclass(frozen=True)
class SelectorCount:
    selector_id: str
    count: int


@dataclass(frozen=True)
class SelectorMatches:
    selector: ReplaySelector
    matches: frozenset[InventoryTest]


@dataclass(frozen=True)
class DeclaredTest:
    name: str
    attributes: str


@dataclass(frozen=True)
class SourceClassification:
    id: str
    package: str
    binary: str
    disposition: ReplayDisposition
    detail: str
    modules: tuple[str, ...] | None = None

    def source_keys(self) -> tuple[SourceKey, ...]:
        if self.modules is None:
            return (SourceKey(self.package, self.binary, None),)
        return tuple(
            SourceKey(self.package, self.binary, module) for module in self.modules
        )

    def contains_test(self, test_name: str) -> bool:
        return self.modules is None or any(
            test_name.startswith(f"{module}::") for module in self.modules
        )


class SelectorDomain(Enum):
    CORE = "core"
    TOOLCHAIN = "toolchain"
    SYSROOT = "sysroot"
    PLATFORM = "platform"
    BROKER = "broker"
    DAEMON = "daemon"
    CARGO = "cargo"
    WHEEL = "wheel"
    CACHE = "cache"


# stringly: edge
def _valid_selector_domains() -> frozenset[str]:
    return frozenset(member.value for member in SelectorDomain)


VALID_SELECTOR_DOMAINS: frozenset[str] = _valid_selector_domains()


def parse_selector_domain(raw: str) -> SelectorDomain:
    for member in SelectorDomain:
        if member.value == raw:
            return member
    raise ValueError(
        f"unknown selector domain: {raw!r}; "
        f"expected one of {sorted(VALID_SELECTOR_DOMAINS)}"
    )


def parse_domains_csv(raw: str | None) -> frozenset[SelectorDomain]:
    if raw is None or not raw.strip():
        return frozenset()
    domains: set[SelectorDomain] = set()
    for token in raw.split(","):
        cleaned = token.strip()
        if not cleaned:
            raise ValueError(f"empty domain token in --domains: {raw!r}")
        domains.add(parse_selector_domain(cleaned))
    return frozenset(domains)


def parse_selector_domains(value: object, label: str) -> tuple[SelectorDomain, ...]:
    if not isinstance(value, list) or not value:
        raise ValueError(f"{label} must be a non-empty array")
    raw_items = cast(list[object], value)
    domains = tuple(
        parse_selector_domain(_require_nonempty_string(item, f"{label}[{index}]"))
        for index, item in enumerate(raw_items)
    )
    if len(set(domains)) != len(domains):
        raise ValueError(f"{label} contains duplicates")
    return domains


@dataclass(frozen=True)
class ReplaySelector:
    id: str
    source: SourceClassification
    detail: str
    test_name: str | None = None
    test_prefix: str | None = None
    targets: tuple[str, ...] | None = None
    domains: tuple[SelectorDomain, ...] = (SelectorDomain.CORE,)

    def applies_to(self, target: str) -> bool:
        return self.targets is None or target in self.targets

    def matches(self, package: str, binary: str, test_name: str) -> bool:
        if self.source.package != package or self.source.binary != binary:
            return False
        if self.test_name is not None:
            return test_name == self.test_name
        assert self.test_prefix is not None
        return test_name.startswith(self.test_prefix)

    def filter_expression(self) -> str:
        expression = f"package({self.source.package}) & binary({self.source.binary})"
        if self.test_name is not None:
            expression += f" & test(/^{self.test_name}$/)"
        else:
            expression += f" & test(/^{self.test_prefix}/)"
        return f"({expression})"


@dataclass(frozen=True)
class CanonicalTarget:
    triple: str
    arch: str
    os: str
    env: str
    unix: bool


@dataclass(frozen=True)
class CanonicalContract:
    targets: tuple[CanonicalTarget, ...]
    replayed: frozenset[str]
    failures: tuple[str, ...]


class HostCfgOp(Enum):
    WINDOWS = "windows"
    UNIX = "unix"
    TARGET_OS = "target_os"
    TARGET_ARCH = "target_arch"
    TARGET_ENV = "target_env"
    ALL = "all"
    ANY = "any"
    NOT = "not"


def parse_host_cfg_op(raw: str) -> HostCfgOp | None:
    for member in HostCfgOp:
        if member.value == raw:
            return member
    return None


@dataclass(frozen=True)
class HostCfgPredicate:
    operation: HostCfgOp
    value: str | None = None
    children: tuple[HostCfgPredicate, ...] = ()

    def matches(self, target: CanonicalTarget) -> bool:
        if self.operation is HostCfgOp.WINDOWS:
            return parse_target_os(target.os) is TargetOs.WINDOWS
        if self.operation is HostCfgOp.UNIX:
            return target.unix
        if self.operation is HostCfgOp.TARGET_OS:
            return target.os == self.value
        if self.operation is HostCfgOp.TARGET_ARCH:
            return target.arch == self.value
        if self.operation is HostCfgOp.TARGET_ENV:
            return target.env == self.value
        if self.operation is HostCfgOp.ALL:
            return all(child.matches(target) for child in self.children)
        if self.operation is HostCfgOp.ANY:
            return any(child.matches(target) for child in self.children)
        if self.operation is HostCfgOp.NOT:
            return not self.children[0].matches(target)
        raise AssertionError(f"unknown host cfg operation: {self.operation}")


@dataclass(frozen=True)
class GatedTest:
    name: str
    predicate: HostCfgPredicate


@dataclass(frozen=True)
class PlatformGatedTest:
    source: SourceKey
    test_name: str
    predicate: HostCfgPredicate


@dataclass(frozen=True)
class OwnershipManifest:
    classifications: tuple[SourceClassification, ...]
    selectors: tuple[ReplaySelector, ...]


@dataclass(frozen=True)
class Selection:
    target: str
    discovered_count: int
    selected_count: int
    test_ids: tuple[str, ...]
    filter_expression: str
    selector_counts: tuple[SelectorCount, ...]


def _require_nonempty_string(value: Any, label: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"{label} must be a non-empty string")
    return value


def _parse_targets(value: Any, label: str) -> tuple[str, ...] | None:
    if value is None:
        return None
    if not isinstance(value, list) or not value:
        raise ValueError(f"{label} must be a non-empty array")
    raw_items = cast(list[object], value)
    targets = tuple(
        _require_nonempty_string(target, f"{label}[{index}]")
        for index, target in enumerate(raw_items)
    )
    if any(not SAFE_TARGET.fullmatch(target) for target in targets):
        raise ValueError(f"{label} contains an unsafe target triple")
    if len(set(targets)) != len(targets):
        raise ValueError(f"{label} contains duplicates")
    return targets


def _target_scopes_overlap(
    left: tuple[str, ...] | None, right: tuple[str, ...] | None
) -> bool:
    return left is None or right is None or not set(left).isdisjoint(right)


def _selector_patterns_overlap(left: ReplaySelector, right: ReplaySelector) -> bool:
    if (
        left.source.package != right.source.package
        or left.source.binary != right.source.binary
    ):
        return False
    if not _target_scopes_overlap(left.targets, right.targets):
        return False
    if left.test_name is not None and right.test_name is not None:
        return left.test_name == right.test_name
    if left.test_prefix is not None and right.test_prefix is not None:
        return left.test_prefix.startswith(
            right.test_prefix
        ) or right.test_prefix.startswith(left.test_prefix)
    exact = left.test_name if left.test_name is not None else right.test_name
    prefix = left.test_prefix if left.test_prefix is not None else right.test_prefix
    assert exact is not None and prefix is not None
    return exact.startswith(prefix)


def parse_manifest(payload: object) -> OwnershipManifest:  # noqa: C901
    if not isinstance(payload, dict):
        raise ValueError("target-run ownership manifest must be a JSON object")
    payload_map = cast(dict[str, object], payload)
    if payload_map.get("schema_version") != SCHEMA_VERSION:
        raise ValueError(
            f"target-run ownership schema_version must be {SCHEMA_VERSION}"
        )
    if payload_map.get("policy_issue") != "soldr#2999":
        raise ValueError("target-run ownership policy_issue must be soldr#2999")
    raw_classifications_obj = payload_map.get("source_classifications")
    raw_selectors_obj = payload_map.get("replay_selectors")
    if not isinstance(raw_classifications_obj, list):
        raise ValueError("target-run source_classifications must be an array")
    if not isinstance(raw_selectors_obj, list):
        raise ValueError("target-run replay_selectors must be an array")
    raw_classifications = cast(list[object], raw_classifications_obj)
    raw_selectors = cast(list[object], raw_selectors_obj)

    classifications: list[SourceClassification] = []
    classifications_by_id: dict[str, SourceClassification] = {}
    classified_sources: dict[SourceKey, str] = {}
    for index, raw_item in enumerate(raw_classifications):
        label = f"source_classifications[{index}]"
        if not isinstance(raw_item, dict):
            raise ValueError(f"{label} must be an object")
        raw = cast(dict[str, object], raw_item)
        allowed = {"id", "package", "binary", "modules", "disposition", "reason"}
        extra = set(raw) - allowed
        missing = {"id", "package", "binary", "disposition", "reason"} - set(raw)
        if extra or missing:
            raise ValueError(
                f"{label} keys disagree: missing={sorted(missing)} extra={sorted(extra)}"
            )
        classification_id = _require_nonempty_string(raw["id"], f"{label}.id")
        package = _require_nonempty_string(raw["package"], f"{label}.package")
        binary = _require_nonempty_string(raw["binary"], f"{label}.binary")
        disposition = _require_nonempty_string(
            raw["disposition"], f"{label}.disposition"
        )
        reason = _require_nonempty_string(raw["reason"], f"{label}.reason")
        if not SAFE_NAME.fullmatch(classification_id):
            raise ValueError(f"{label}.id contains unsafe characters")
        if not SAFE_NAME.fullmatch(package) or not SAFE_NAME.fullmatch(binary):
            raise ValueError(
                f"{label} package/binary contains unsafe filter characters"
            )
        try:
            replay_disposition = ReplayDisposition(disposition)
        except ValueError as exc:
            choices = sorted(member.value for member in ReplayDisposition)
            raise ValueError(f"{label}.disposition must be one of {choices}") from exc
        raw_modules = raw.get("modules")
        modules: tuple[str, ...] | None
        if raw_modules is None:
            modules = None
        elif not isinstance(raw_modules, list) or not raw_modules:
            raise ValueError(f"{label}.modules must be a non-empty array")
        else:
            raw_modules_list = cast(list[object], raw_modules)
            modules = tuple(
                _require_nonempty_string(module, f"{label}.modules[{module_index}]")
                for module_index, module in enumerate(raw_modules_list)
            )
            if any(not SAFE_NAME.fullmatch(module) for module in modules):
                raise ValueError(f"{label}.modules contains unsafe characters")
            if len(set(modules)) != len(modules):
                raise ValueError(f"{label}.modules contains duplicates")
        if classification_id in classifications_by_id:
            raise ValueError(f"duplicate source classification id: {classification_id}")
        classification = SourceClassification(
            classification_id,
            package,
            binary,
            replay_disposition,
            reason,
            modules,
        )
        for source_key in classification.source_keys():
            if source_key in classified_sources:
                raise ValueError(
                    "overlapping source classifications: "
                    f"{classified_sources[source_key]} and {classification_id} both classify "
                    f"{source_key}"
                )
            classified_sources[source_key] = classification_id
        classifications.append(classification)
        classifications_by_id[classification_id] = classification

    selectors: list[ReplaySelector] = []
    selector_ids: set[str] = set()
    for index, raw_sel in enumerate(raw_selectors):
        label = f"replay_selectors[{index}]"
        if not isinstance(raw_sel, dict):
            raise ValueError(f"{label} must be an object")
        raw = cast(dict[str, object], raw_sel)
        allowed = {
            "id",
            "source_id",
            "test_name",
            "test_prefix",
            "targets",
            "domains",
            "reason",
        }
        extra = set(raw) - allowed
        missing = {"id", "source_id", "reason"} - set(raw)
        if extra or missing:
            raise ValueError(
                f"{label} keys disagree: missing={sorted(missing)} extra={sorted(extra)}"
            )
        selector_id = _require_nonempty_string(raw["id"], f"{label}.id")
        source_id = _require_nonempty_string(raw["source_id"], f"{label}.source_id")
        reason = _require_nonempty_string(raw["reason"], f"{label}.reason")
        if not SAFE_NAME.fullmatch(selector_id):
            raise ValueError(f"{label}.id contains unsafe characters")
        if selector_id in selector_ids:
            raise ValueError(f"duplicate replay selector id: {selector_id}")
        selector_ids.add(selector_id)
        source = classifications_by_id.get(source_id)
        if source is None:
            raise ValueError(
                f"{label}.source_id refers to stale classification {source_id}"
            )
        if source.disposition is not ReplayDisposition.TARGET_REPLAY:
            raise ValueError(
                f"{label} selects {source_id}, which is classified native-linux-once"
            )
        has_name = "test_name" in raw
        has_prefix = "test_prefix" in raw
        if has_name == has_prefix:
            raise ValueError(
                f"{label} must contain exactly one of test_name/test_prefix"
            )
        test_name = (
            _require_nonempty_string(raw["test_name"], f"{label}.test_name")
            if has_name
            else None
        )
        test_prefix = (
            _require_nonempty_string(raw["test_prefix"], f"{label}.test_prefix")
            if has_prefix
            else None
        )
        pattern = test_name if test_name is not None else test_prefix
        assert pattern is not None
        if not SAFE_TEST.fullmatch(pattern):
            raise ValueError(f"{label} selector contains unsafe filter characters")
        if not source.contains_test(pattern):
            raise ValueError(
                f"{label} selector {pattern!r} is outside classified source {source_id}"
            )
        domains = (
            parse_selector_domains(raw["domains"], f"{label}.domains")
            if "domains" in raw
            else (SelectorDomain.CORE,)
        )
        selector = ReplaySelector(
            selector_id,
            source,
            reason,
            test_name,
            test_prefix,
            _parse_targets(raw.get("targets"), f"{label}.targets"),
            domains,
        )
        for earlier in selectors:
            if _selector_patterns_overlap(earlier, selector):
                raise ValueError(
                    f"overlapping replay selectors: {earlier.id} and {selector.id}"
                )
        selectors.append(selector)

    for classification in classifications:
        if classification.disposition is not ReplayDisposition.TARGET_REPLAY:
            continue
        source_selectors = [
            selector
            for selector in selectors
            if selector.source.id == classification.id
        ]
        if not source_selectors:
            raise ValueError(
                f"target-replay classification {classification.id} has no positive selector"
            )
        for module in classification.modules or ():
            module_prefix = f"{module}::"
            if not any(
                (selector.test_name or selector.test_prefix or "").startswith(
                    module_prefix
                )
                for selector in source_selectors
            ):
                raise ValueError(
                    f"target-replay source {classification.id} module {module} "
                    "has no positive selector"
                )
    return OwnershipManifest(tuple(classifications), tuple(selectors))


def load_manifest(path: Path) -> OwnershipManifest:
    if not path.is_file():
        raise ValueError(f"target-run ownership manifest is missing: {path}")
    return parse_manifest(json.loads(path.read_text(encoding="utf-8")))


def _inventory_tests(payload: object) -> tuple[InventoryTest, ...]:
    if not isinstance(payload, dict):
        raise ValueError("nextest list JSON must be an object")
    payload_map = cast(dict[str, object], payload)
    suites_obj = payload_map.get("rust-suites")
    if not isinstance(suites_obj, dict):
        raise ValueError("nextest list JSON is missing rust-suites object")
    suites = cast(dict[str, object], suites_obj)
    tests: list[InventoryTest] = []
    for suite_id, raw_suite_obj in suites.items():
        if not isinstance(raw_suite_obj, dict):
            raise ValueError(f"nextest suite {suite_id!r} must be an object")
        raw_suite = cast(dict[str, object], raw_suite_obj)
        package = raw_suite.get("package-name")
        binary = raw_suite.get("binary-name")
        testcases_obj = raw_suite.get("testcases")
        if not isinstance(package, str) or not isinstance(binary, str):
            raise ValueError(
                f"nextest suite {suite_id!r} is missing package-name/binary-name"
            )
        if not isinstance(testcases_obj, dict):
            raise ValueError(f"nextest suite {suite_id!r} is missing testcases")
        testcases = cast(dict[object, object], testcases_obj)
        tests.extend(
            InventoryTest(package, binary, name)
            for name in testcases
            if isinstance(name, str)
        )
    declared_count = payload_map.get("test-count")
    if not isinstance(declared_count, int) or isinstance(declared_count, bool):
        raise ValueError("nextest list JSON is missing integer test-count")
    if declared_count != len(tests):
        raise ValueError(
            "nextest list test-count disagrees with suites: "
            f"declared={declared_count} observed={len(tests)}"
        )
    return tuple(sorted(tests))


def build_filter_expression(
    manifest: OwnershipManifest,
    target: str,
    *,
    domains: frozenset[SelectorDomain] = frozenset(),
) -> str:
    """The ownership filter expression, without a nextest inventory.

    ``build_selection`` needs a real ``nextest list`` inventory only to
    validate that every selector actually matches something (a selector
    matching zero tests is stale). The expression it returns,
    ``Selection.filter_expression``, is a pure function of the selectors
    alone -- `` " | ".join(selector.filter_expression() for selector in
    selectors)`` -- and can be computed before that inventory exists.

    This is what lets a Recovery guest (soldr#3076/soldr#3078), which has no
    Linux-side nextest to list against before it boots, still be handed the
    positive filter it should replay. The inventory validation this skips is
    not dropped: it still runs after the guest reports back, against the
    ``nextest list`` JSON the guest itself produced, via ``build_selection``.
    """
    applicable = tuple(
        selector for selector in manifest.selectors if selector.applies_to(target)
    )
    if not applicable:
        raise ValueError(
            f"target-run ownership selects no selectors for target {target}; "
            "the filter would replay nothing"
        )
    if domains:
        effective_domains = domains | frozenset({SelectorDomain.CORE})
        selectors = tuple(
            selector
            for selector in applicable
            if not effective_domains.isdisjoint(selector.domains)
        )
        if not selectors:
            raise ValueError(
                f"target-run ownership selects no selectors for target {target} "
                "for the requested domains; the filter would replay nothing"
            )
    else:
        selectors = applicable
    return " | ".join(selector.filter_expression() for selector in selectors)


def build_selection(
    manifest: OwnershipManifest,
    inventory: object,
    target: str,
    *,
    domains: frozenset[SelectorDomain] = frozenset(),
) -> Selection:
    all_target_selectors = tuple(
        selector for selector in manifest.selectors if selector.applies_to(target)
    )
    tests = _inventory_tests(inventory)
    validated: set[InventoryTest] = set()
    matches_by_selector: list[SelectorMatches] = []
    for selector in all_target_selectors:
        matches = frozenset(
            test
            for test in tests
            if selector.matches(test.package, test.binary, test.name)
        )
        if not matches:
            raise ValueError(
                f"target-run selector {selector.id!r} matched no tests for target {target}; "
                "the selector is stale or the archive lost required native coverage"
            )
        overlap = validated.intersection(matches)
        if overlap:
            example = sorted(overlap)[0].test_id()
            raise ValueError(
                f"target-run selector {selector.id!r} overlaps an earlier selector at {example}"
            )
        validated.update(matches)
        matches_by_selector.append(SelectorMatches(selector, matches))

    if domains:
        effective_domains = domains | frozenset({SelectorDomain.CORE})
        active_matches = tuple(
            entry
            for entry in matches_by_selector
            if not effective_domains.isdisjoint(entry.selector.domains)
        )
    else:
        active_matches = tuple(matches_by_selector)

    selected: set[InventoryTest] = set()
    selector_counts: list[SelectorCount] = []
    active_selectors: list[ReplaySelector] = []
    for entry in active_matches:
        selected.update(entry.matches)
        selector_counts.append(SelectorCount(entry.selector.id, len(entry.matches)))
        active_selectors.append(entry.selector)
    if not selected:
        raise ValueError(f"target-run ownership selects zero tests for target {target}")

    test_ids = tuple(test.test_id() for test in sorted(selected))
    expression = " | ".join(
        selector.filter_expression() for selector in active_selectors
    )
    return Selection(
        target=target,
        discovered_count=len(tests),
        selected_count=len(selected),
        test_ids=test_ids,
        filter_expression=expression,
        selector_counts=tuple(selector_counts),
    )


def _is_host_sensitive(source: str) -> bool:
    return HOST_CFG.search(source) is not None or any(
        marker in source for marker in HOST_MARKERS
    )


def _declared_tests(source: str) -> tuple[DeclaredTest, ...]:
    """Return directly declared test names and their attribute blocks."""

    return tuple(
        DeclaredTest(match.group("name"), match.group("attrs"))
        for match in TEST_DECLARATION.finditer(source)
        if TEST_ATTRIBUTE.search(match.group("attrs")) is not None
    )


def _split_cfg_arguments(value: str) -> tuple[str, ...]:  # noqa: C901
    arguments: list[str] = []
    start = 0
    depth = 0
    quoted = False
    escaped = False
    for index, character in enumerate(value):
        if quoted:
            if escaped:
                escaped = False
            elif character == "\\":
                escaped = True
            elif character == '"':
                quoted = False
            continue
        if character == '"':
            quoted = True
        elif character == "(":
            depth += 1
        elif character == ")":
            depth -= 1
            if depth < 0:
                raise ValueError(f"unbalanced host cfg expression: {value!r}")
        elif character == "," and depth == 0:
            arguments.append(value[start:index].strip())
            start = index + 1
    if quoted or depth != 0:
        raise ValueError(f"unbalanced host cfg expression: {value!r}")
    arguments.append(value[start:].strip())
    if any(not argument for argument in arguments):
        raise ValueError(f"empty host cfg operand: {value!r}")
    return tuple(arguments)


def _parse_host_cfg(expression: str) -> HostCfgPredicate:
    expression = expression.strip()
    op = parse_host_cfg_op(expression)
    if op in (HostCfgOp.WINDOWS, HostCfgOp.UNIX):
        return HostCfgPredicate(op)
    keyed = re.fullmatch(
        r'(target_os|target_arch|target_env)\s*=\s*"([A-Za-z0-9_.-]*)"',
        expression,
    )
    if keyed is not None:
        keyed_op = parse_host_cfg_op(keyed.group(1))
        assert keyed_op is not None
        return HostCfgPredicate(keyed_op, keyed.group(2))
    compound = re.fullmatch(r"(all|any|not)\s*\((.*)\)", expression)
    if compound is not None:
        compound_op = parse_host_cfg_op(compound.group(1))
        assert compound_op is not None
        children = tuple(
            _parse_host_cfg(argument)
            for argument in _split_cfg_arguments(compound.group(2))
        )
        if compound_op is HostCfgOp.NOT and len(children) != 1:
            raise ValueError("host cfg not(...) requires exactly one operand")
        return HostCfgPredicate(compound_op, children=children)
    raise ValueError(
        "unsupported or ambiguous host cfg; expected windows/unix, "
        "target_os/target_arch/target_env, or all/any/not over those predicates: "
        f"{expression!r}"
    )


def _attributes_host_cfg(attributes: str) -> HostCfgPredicate | None:
    predicates: list[HostCfgPredicate] = []
    for match in ATTRIBUTE_LINE.finditer(attributes):
        body = match.group("body").strip()
        if body.startswith("cfg_attr(") and HOST_CFG_TERM.search(body) is not None:
            raise ValueError(
                "unsupported or ambiguous host cfg: cfg_attr does not gate test execution"
            )
        if not body.startswith("cfg("):
            continue
        if not body.endswith(")"):
            if HOST_CFG_TERM.search(body) is not None:
                raise ValueError(f"unsupported or ambiguous host cfg: {body!r}")
            continue
        expression = body[4:-1]
        if HOST_CFG_TERM.search(expression) is not None:
            predicates.append(_parse_host_cfg(expression))
    if HOST_CFG.search(attributes) is not None and not predicates:
        raise ValueError(
            f"unsupported or ambiguous host cfg attributes: {attributes!r}"
        )
    if not predicates:
        return None
    if len(predicates) == 1:
        return predicates[0]
    return HostCfgPredicate(HostCfgOp.ALL, children=tuple(predicates))


def _platform_gated_tests(
    source: str, module: str | None, *, module_attributes: str = ""
) -> tuple[GatedTest, ...]:
    """Return test IDs and the host cfg that controls their compilation."""

    module_predicate = _attributes_host_cfg(module_attributes)
    tests: list[GatedTest] = []
    for declared in _declared_tests(source):
        name = declared.name
        test_predicate = _attributes_host_cfg(declared.attributes)
        predicates = tuple(
            predicate
            for predicate in (module_predicate, test_predicate)
            if predicate is not None
        )
        if not predicates:
            continue
        predicate = (
            predicates[0]
            if len(predicates) == 1
            else HostCfgPredicate(HostCfgOp.ALL, children=predicates)
        )
        test_name = f"{module}::{name}" if module is not None else name
        tests.append(GatedTest(test_name, predicate))
    return tuple(tests)


def _canonical_target(triple: str) -> CanonicalTarget:
    parsed = try_parse_target_triple(triple)
    if parsed is not None:
        return CanonicalTarget(
            parsed.as_str(),
            parsed.rust_cfg_arch,
            parsed.rust_cfg_os,
            parsed.rust_cfg_env,
            parsed.is_unix,
        )
    arch = triple.split("-", 1)[0]
    if "-pc-windows-" in triple:
        return CanonicalTarget(triple, arch, "windows", triple.rsplit("-", 1)[1], False)
    if triple.endswith("-apple-darwin"):
        return CanonicalTarget(triple, arch, "macos", "", True)
    if "-unknown-linux-" in triple:
        return CanonicalTarget(triple, arch, "linux", triple.rsplit("-", 1)[1], True)
    raise ValueError(f"unsupported canonical target triple for host cfg: {triple}")


# stringly: edge
def _is_cross_ci_entry(ci: object) -> bool:
    if not isinstance(ci, dict):
        return False
    ci_map = cast(dict[str, object], ci)
    return ci_map.get("kind") == "cross" and isinstance(ci_map.get("run_job"), str)


# stringly: edge
def _is_shared_test_support_module(module: str) -> bool:
    return module == "common"


def _load_canonical_targets(repo_root: Path) -> CanonicalContract:
    contract_path = repo_root / "ci" / "canonical-targets.json"
    if not contract_path.is_file():
        # Focused source fixtures need not reproduce the repository CI contract.
        return CanonicalContract((), frozenset(), ())
    payload_obj: object = json.loads(contract_path.read_text(encoding="utf-8"))
    raw_targets_obj = (
        cast(dict[str, object], payload_obj).get("targets")
        if isinstance(payload_obj, dict)
        else None
    )
    if not isinstance(raw_targets_obj, list):
        return CanonicalContract(
            (),
            frozenset(),
            (f"canonical target contract has no targets array: {contract_path}",),
        )
    raw_targets = cast(list[object], raw_targets_obj)

    canonical: dict[str, CanonicalTarget] = {}
    replayed: set[str] = set()
    failures: list[str] = []
    for raw_item in raw_targets:
        if not isinstance(raw_item, dict):
            failures.append(
                f"canonical target contract contains an invalid target: {raw_item!r}"
            )
            continue
        raw = cast(dict[str, object], raw_item)
        triple = raw.get("triple")
        if not isinstance(triple, str):
            failures.append(
                f"canonical target contract contains an invalid target: {raw!r}"
            )
            continue
        try:
            canonical[triple] = _canonical_target(triple)
        except ValueError as error:
            failures.append(str(error))
            continue
        if _is_cross_ci_entry(raw.get("ci")):
            replayed.add(triple)
    return CanonicalContract(
        tuple(canonical.values()), frozenset(replayed), tuple(failures)
    )


def _validate_selector_target_scopes(
    manifest: OwnershipManifest,
    canonical: dict[str, CanonicalTarget],
    replayed: frozenset[str],
) -> list[str]:
    """Reject target scopes that cannot reach any canonical target-run lane."""

    if not canonical:
        return []

    failures: list[str] = []
    for selector in manifest.selectors:
        if selector.targets is None:
            continue
        unknown = sorted(set(selector.targets) - set(canonical))
        if unknown:
            failures.append(
                f"target-run selector {selector.id} names non-canonical targets: {unknown}"
            )
        if set(selector.targets).isdisjoint(replayed):
            failures.append(
                f"target-run selector {selector.id} applies to no canonical replay lane"
            )
    return failures


def validate_source_ownership(manifest: OwnershipManifest, repo_root: Path) -> None:  # noqa: C901
    """Fail on unclassified host source or a stale/overlapping classification."""

    classifications = {
        key: classification
        for classification in manifest.classifications
        for key in classification.source_keys()
    }
    crates_root = repo_root / "crates"
    failures: list[str] = []
    observed_sources: set[SourceKey] = set()
    host_sensitive_sources: set[SourceKey] = set()
    category_binaries: set[CategoryBinary] = set()
    platform_gated_tests: list[PlatformGatedTest] = []

    contract = _load_canonical_targets(repo_root)
    canonical = {target.triple: target for target in contract.targets}
    replayed = contract.replayed
    failures.extend(contract.failures)
    failures.extend(_validate_selector_target_scopes(manifest, canonical, replayed))

    if crates_root.is_dir():
        for crate in sorted(path for path in crates_root.iterdir() if path.is_dir()):
            package = crate.name
            tests_root = crate / "tests"
            if not tests_root.is_dir():
                continue

            for main_path in sorted(tests_root.glob("*/main.rs")):
                binary = main_path.parent.name
                category_binaries.add(CategoryBinary(package, binary))
                main_source = main_path.read_text(encoding="utf-8")
                for declaration in MODULE_DECLARATION.finditer(main_source):
                    module = declaration.group("name")
                    if _is_shared_test_support_module(module):
                        continue
                    attrs = declaration.group("attrs")
                    path_match = PATH_ATTRIBUTE.search(attrs)
                    if path_match is not None:
                        module_path = (main_path.parent / path_match.group(1)).resolve()
                    else:
                        module_path = main_path.parent / f"{module}.rs"
                    source_key = SourceKey(package, binary, module)
                    observed_sources.add(source_key)
                    if not module_path.is_file():
                        failures.append(
                            f"{main_path.relative_to(repo_root)} declares missing {module}.rs"
                        )
                        continue
                    module_source = module_path.read_text(encoding="utf-8")
                    if _is_host_sensitive(module_source):
                        host_sensitive_sources.add(source_key)
                    platform_gated_tests.extend(
                        PlatformGatedTest(source_key, gated.name, gated.predicate)
                        for gated in _platform_gated_tests(
                            module_source,
                            module,
                            module_attributes=attrs,
                        )
                    )

            for source_path in sorted(tests_root.glob("*.rs")):
                binary = source_path.stem
                source_key = SourceKey(package, binary, None)
                observed_sources.add(source_key)
                source = source_path.read_text(encoding="utf-8")
                if _is_host_sensitive(source):
                    host_sensitive_sources.add(source_key)
                platform_gated_tests.extend(
                    PlatformGatedTest(source_key, gated.name, gated.predicate)
                    for gated in _platform_gated_tests(source, None)
                )

    platform_root = repo_root / "crates" / "soldr-platform"
    if platform_root.is_dir():
        platform_key = SourceKey("soldr-platform", "soldr_platform", None)
        observed_sources.add(platform_key)
        host_sensitive_sources.add(platform_key)

    for source_key in sorted(host_sensitive_sources):
        if source_key not in classifications:
            module_note = (
                f" module={source_key.module}" if source_key.module is not None else ""
            )
            failures.append(
                "unclassified host-sensitive test source: "
                f"package={source_key.package} binary={source_key.binary}{module_note}"
            )

    for gated_test in sorted(
        platform_gated_tests, key=lambda item: (item.source, item.test_name)
    ):
        package = gated_test.source.package
        binary = gated_test.source.binary
        test_name = gated_test.test_name
        predicate = gated_test.predicate
        matching_selectors = tuple(
            selector.matches(package, binary, test_name)
            for selector in manifest.selectors
        )
        selectors = tuple(
            selector
            for selector, matches in zip(
                manifest.selectors, matching_selectors, strict=True
            )
            if matches
        )
        if not selectors:
            failures.append(
                "platform-gated test lacks a positive replay selector: "
                f"package={package} binary={binary} test={test_name}"
            )
            continue
        if canonical and not any(
            predicate.matches(canonical[target])
            for selector in selectors
            for target in (selector.targets or tuple(sorted(replayed)))
            if target in replayed and target in canonical
        ):
            failures.append(
                "platform-gated test has no replay selector on a compatible target: "
                f"package={package} binary={binary} test={test_name}"
            )

    for source_key, classification in classifications.items():
        if source_key not in observed_sources:
            failures.append(
                f"stale source classification {classification.id}: no source for {source_key}"
            )
        if (
            source_key.module is None
            and CategoryBinary(source_key.package, source_key.binary)
            in category_binaries
        ):
            failures.append(
                f"source classification {classification.id} covers category binary "
                f"{source_key.package}::{source_key.binary} without explicit modules"
            )

    if failures:
        raise ValueError("\n".join(failures))


def append_summary(path: Path, selection: Selection) -> None:
    with path.open("a", encoding="utf-8", newline="\n") as stream:
        stream.write("\n### Native target-run ownership\n\n")
        stream.write(f"- Target: `{selection.target}`\n")
        stream.write(
            f"- Complete archive inventory: {selection.discovered_count} tests\n"
        )
        stream.write(
            f"- Positively selected for native replay: {selection.selected_count} tests\n"
        )
        stream.write("\n| Replay selector | Tests |\n| --- | ---: |\n")
        for entry in selection.selector_counts:
            stream.write(f"| `{entry.selector_id}` | {entry.count} |\n")


def write_filter(path: Path, expression: str) -> None:
    """Write one filter line without host-native newline translation."""

    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="\n") as stream:
        stream.write(expression)
        stream.write("\n")


class _CliArgs(NamedTuple):
    manifest: Path
    repo_root: Path
    list_json: Path | None
    target: str | None
    filter_output: Path | None
    github_summary: Path | None
    domains: str
    check_source_only: bool
    filter_only: bool


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.manifest, Path)
        or not isinstance(raw.repo_root, Path)
        or not isinstance(raw.list_json, Path | None)
        or not isinstance(raw.target, str | None)
        or not isinstance(raw.filter_output, Path | None)
        or not isinstance(raw.github_summary, Path | None)
        or not isinstance(raw.domains, str)
        or not isinstance(raw.check_source_only, bool)
        or not isinstance(raw.filter_only, bool)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        manifest=raw.manifest,
        repo_root=raw.repo_root,
        list_json=raw.list_json,
        target=raw.target,
        filter_output=raw.filter_output,
        github_summary=raw.github_summary,
        domains=raw.domains,
        check_source_only=raw.check_source_only,
        filter_only=raw.filter_only,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--repo-root", type=Path, required=True)
    parser.add_argument("--list-json", type=Path)
    parser.add_argument("--target")
    parser.add_argument("--filter-output", type=Path)
    parser.add_argument("--github-summary", type=Path)
    parser.add_argument(
        "--domains",
        default="",
        help=(
            "optional comma-separated selector domains to narrow native "
            "replay (core is always included; empty selects all owned "
            "selectors for the target)"
        ),
    )
    parser.add_argument("--check-source-only", action="store_true")
    parser.add_argument(
        "--filter-only",
        action="store_true",
        help=(
            "write the target-run filter expression without a nextest "
            "inventory (soldr#3078: the Recovery guest needs the filter "
            "before it can produce one). The inventory validation still "
            "runs later via the normal --list-json selection mode, against "
            "the inventory that guest run produces."
        ),
    )
    args = _parse_cli_args(parser, argv)
    requested_domains = parse_domains_csv(args.domains)

    manifest = load_manifest(args.manifest)
    validate_source_ownership(manifest, args.repo_root)
    if args.check_source_only:
        return 0
    if args.filter_only:
        if args.target is None or args.filter_output is None:
            parser.error("--filter-only requires --target and --filter-output")
        expression = build_filter_expression(
            manifest, args.target, domains=requested_domains
        )
        write_filter(args.filter_output, expression)
        domain_note = (
            f" domains={','.join(sorted(d.value for d in requested_domains))}"
            if requested_domains
            else ""
        )
        print(f"target-run ownership (filter-only): target={args.target}{domain_note}")
        return 0
    if args.list_json is None or args.target is None or args.filter_output is None:
        parser.error("selection requires --list-json, --target, and --filter-output")
    inventory: object = json.loads(args.list_json.read_text(encoding="utf-8"))
    if not isinstance(inventory, dict):
        raise ValueError("nextest list JSON must be an object")
    selection = build_selection(
        manifest,
        cast(dict[str, object], inventory),
        args.target,
        domains=requested_domains,
    )
    write_filter(args.filter_output, selection.filter_expression)
    if args.github_summary is not None:
        append_summary(args.github_summary, selection)
    domain_note = (
        f" domains={','.join(sorted(d.value for d in requested_domains))}"
        if requested_domains
        else ""
    )
    print(
        "target-run ownership: "
        f"target={selection.target} discovered={selection.discovered_count} "
        f"selected={selection.selected_count}{domain_note}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
