#!/usr/bin/env python3
"""Measure real page delivery and retained Web response costs on owned nodes.

Uses the existing content gateway, browser engine, Native/WASM entry and limits.
No payloads are logged. RSS samples include the actual consumer and renderer;
WASM linear memory is reported separately because releasing Rust buffers does
not shrink a WebAssembly.Memory allocation.
"""
import argparse
import asyncio
import base64
import json
import os
from pathlib import Path
import threading
import time

from aiohttp import web

from check_web_service import OwnedNode, WebRunner
from forwarding_local_resources import configure_local_resources
from web_browser_runtime import BrowserWebRequests, WebBrowser
from web_content_gateway import ContentGateway
from web_process_owner import register_process
from web_protocol_target import WebTarget

MAX_BODY = 8 * 1024 * 1024
NEAR_LIMIT = MAX_BODY - 64 * 1024


def resident_bytes(pid):
    try:
        rows = Path(f"/proc/{pid}/status").read_text().splitlines()
        return next(int(row.split()[1]) * 1024 for row in rows if row.startswith("VmRSS:"))
    except (OSError, StopIteration):
        return None


class ResidentSamples:
    def __init__(self, processes):
        self.processes = processes
        self.samples, self.phase = [], "setup"
        self.stopped = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def run(self):
        while not self.stopped.is_set():
            self.samples.append(dict(seconds=time.monotonic(), phase=self.phase,
                                     rss={name: resident_bytes(pid) for name, pid in self.processes.items()}))
            self.stopped.wait(.02)

    def close(self):
        self.stopped.set()
        self.thread.join(timeout=2)
        assert not self.thread.is_alive()


class CostTarget(WebTarget):
    async def handle(self, request):
        if request.path == "/measure-page":
            self.requests.append(request.path)
            count, size, delay, hold = [int(request.query.get(name, default))
                                      for name, default in [("count", "1"), ("size", "1024"), ("delay", "0"), ("hold", "0")]]
            page = """<!doctype html><p id="ready">MioCube content response</p><script>
window.measurement={started:performance.now(),done:false,resources:[]};
const count=COUNT,size=SIZE,delay=DELAY,hold=HOLD;
window.measurement.plan={count,size,delay,hold};
Promise.all(Array.from({length:count},async(_,index)=>{
 const result={index,started:performance.now(),bytes:0,exact:true};
 window.measurement.resources.push(result);
 const response=await fetch('/measure-body?index='+index+'&size='+size+'&delay='+delay+'&hold='+hold);
 result.headers=performance.now();result.status=response.status;
 const reader=response.body.getReader();
 while(true){const {done,value}=await reader.read();if(done)break;
  result.firstReadable??=performance.now();result.bytes+=value.length;
  result.exact&&=value.every(byte=>byte===65+(index%26));}
 result.finished=performance.now();
})).then(()=>{window.measurement.done=true;window.measurement.finished=performance.now();},error=>{
 window.measurement.error=error.name;window.measurement.done=true;window.measurement.finished=performance.now();});
</script>""".replace("COUNT", str(count)).replace("SIZE", str(size)).replace("DELAY", str(delay)).replace("HOLD", str(hold))
            return web.Response(content_type="text/html", text=page)
        if request.path == "/measure-body":
            self.requests.append(request.path)
            size, index = int(request.query["size"]), int(request.query.get("index", "0"))
            delay = int(request.query.get("delay", "0")) / 1000
            assert 0 <= size <= MAX_BODY + 1 and 0 <= delay <= 2
            row = dict(index=index, bytes=size, started=time.monotonic(), completed=False)
            self.deliveries.append(row)
            response = web.StreamResponse(status=200, headers={"Content-Type": "application/octet-stream"})
            await response.prepare(request)
            chunk = bytes([65 + index % 26]) * 65536
            try:
                for offset in range(0, size, len(chunk)):
                    await response.write(chunk[:min(len(chunk), size-offset)])
                    if offset == 0:
                        row["first_written"] = time.monotonic()
                        if delay:
                            await asyncio.sleep(delay)
                        if request.query.get("hold") == "1":
                            while not self.first_chunk_release.is_set():
                                if request.transport is None or request.transport.is_closing():
                                    raise ConnectionResetError()
                                await asyncio.sleep(.02)
                await response.write_eof()
                row["completed"] = True
            except ConnectionResetError:
                row["cancelled"] = True
            row["finished"] = time.monotonic()
            return response
        return await super().handle(request)


class ConsumptionRunner(WebRunner):
    wait_seconds = 30

    def observe(self, predicate, label, interval=.02):
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            value = predicate()
            if value:
                return value
            time.sleep(interval)
        self.overruns.append(label)
        self.record("controller", "original_observation_window_exceeded", dict(case=label, seconds=60))
        if self.args.observe_completion:
            # A separate completion observation, not a changed product/60s SLA.
            completion_deadline = time.monotonic() + 60
            while time.monotonic() < completion_deadline:
                value = predicate()
                if value:
                    return value
                time.sleep(interval)
        return None

    def record(self, node, operation, result):
        if operation in {"web_result", "web_request_result"} and result.get("ok"):
            value = result["result"]
            if "response" in value:
                response = value["response"]
                result = dict(id=result["id"], ok=True, result=dict(pending=False,
                    status=response["status"], encoded_body_bytes=len(response["body"]), body_omitted=True))
        super().record(node, operation, result)

    def snapshot(self, label):
        value = dict(phase=label, seconds=time.monotonic(),
                     browser=self.browser.call("web_memory_snapshot"), consumer=self.status())
        if hasattr(self, "samples"):
            self.samples.processes = {**self.samples.processes, **{
                "browser:" + str(row["id"]): row["id"] for row in value["browser"]["browserProcesses"]}}
        if self.consumer is not None:
            value["native_rss_bytes"] = resident_bytes(self.consumer.process.pid)
        value["content_gateway_rss_bytes"] = resident_bytes(os.getpid())
        self.memory.append(value)
        self.record("controller", "web_memory", value)
        return value

    def page(self, label, count, size, delay=0, hold=False):
        self.samples.phase = label
        self.gateway.target = self.target.url + f"measure-page?count={count}&size={size}&delay={delay}&hold={int(hold)}"
        before = len(self.target.deliveries)
        self.snapshot(label + ":before")
        self.browser.call("content_open", self.gateway.bootstrap)
        self.browser.call("content_wait", self.gateway.target[len(self.target.url)-1:])
        if hold:
            self.until(lambda: self.browser.call("content_evaluate", "window.measurement?.resources.some(r=>r.firstReadable!==undefined)"),
                       "content did not read the first chunk while the target held the remainder", seconds=15)
            assert not self.target.deliveries[before]["completed"]
            self.target.first_chunk_release.set()
        def finished():
            self.snapshot(label + ":progress")
            value = self.browser.call("content_evaluate", "window.measurement||null")
            return value and value.get("plan") == dict(count=count, size=size, delay=delay, hold=int(hold)) and value.get("done") and value
        result = self.observe(finished, label, interval=.1)
        assert result and result["done"], label
        self.pages[label] = result
        assert not result.get("error"), dict(page=label, result=result)
        assert len(result["resources"]) == count
        assert all(row["status"] == 200 and row["bytes"] == size and row["exact"] for row in result["resources"])
        self.until(lambda: self.status()["request_handles"] == 0 and self.active() == 0,
                   "page consumption retained response owners")
        result["navigation"] = self.browser.call("content_evaluate", "(()=>{const n=performance.getEntriesByType('navigation')[0];return {responseStart:n.responseStart,responseEnd:n.responseEnd,domContentLoaded:n.domContentLoadedEventEnd,paints:performance.getEntriesByType('paint').map(p=>({name:p.name,startTime:p.startTime}))}})()")
        result["provider_deliveries"] = self.target.deliveries[before:]
        self.snapshot(label + ":consumed")

    def retain(self, count, label):
        self.samples.phase = label
        self.snapshot(label + ":before")
        jobs = [self.begin(dict(url=self.target.url + f"measure-body?index={index}&size={NEAR_LIMIT}",
                                method="GET", headers=[], body=""))["id"] for index in range(count)]
        assert self.observe(lambda: self.active() == 0, label), "near-limit completed responses did not settle"
        assert self.status()["request_handles"] == count
        self.snapshot(label + ":retained")
        return jobs

    def legacy_retention(self, maximum):
        jobs = self.retain(maximum, "completed_handles")
        self.samples.phase = "serialize_and_consume"
        started = time.monotonic()
        response = self.result(jobs.pop(0))["response"]
        seconds = time.monotonic() - started
        encoded = len(response["body"])
        assert base64.b64decode(response["body"], validate=True) == b"A" * NEAR_LIMIT
        del response
        self.snapshot("serialize_and_consume:after")
        self.samples.phase = "verify_all_completed_results"
        for index, job in enumerate(jobs, 1):
            response = self.result(job)["response"]
            assert response["status"] == 200
            assert base64.b64decode(response["body"], validate=True) == bytes([65 + index % 26]) * NEAR_LIMIT
            del response
        assert self.status()["request_handles"] == 0
        self.snapshot("all_completed_results:independently_read")
        jobs = self.retain(maximum, "repeat_completed_handles")
        for job in jobs:
            self.cancel(job)
        self.snapshot("repeat_completed_handles:cancelled")
        return dict(maximum_completed_handles=maximum, retained_payload_bytes=maximum*NEAR_LIMIT,
                    consumed_response_base64_bytes=encoded, consume_seconds=seconds,
                    all_completed_bodies_independently_verified=True, same_capacity_reused=True)

    def paused_streams(self, maximum):
        self.samples.phase = "paused_streaming_readers"
        self.snapshot("paused_streaming_readers:before")
        jobs = [self.stream_begin(dict(url=self.target.url + f"measure-body?index={index}&size={NEAR_LIMIT}",
                                       method="GET", headers=[], body=""))["id"] for index in range(maximum)]
        for job in jobs:
            head = None
            def received_head():
                nonlocal head
                value = self.stream_read(job)
                if not value["pending"]:
                    head = value["event"]
                    return True
                return False
            self.until(received_head, "streaming response did not deliver a head")
            assert head["type"] == "head" and head["response"]["status"] == 200
        status = self.status()
        assert status["request_handles"] == status["streaming_response_handles"] == maximum
        assert status["response_queue_capacity"] == 4 and status["response_chunk_bytes"] == 65536
        before = len(self.target.requests)
        self.reject_stream(self.target.url)
        assert len(self.target.requests) == before
        capacity_response = self.browser.call("content_evaluate",
            "fetch('/while-sdk-at-capacity').then(response=>response.status)")
        assert capacity_response == 502, capacity_response
        assert len(self.target.requests) == before
        # The page reader is deliberately paused after headers; completed-body
        # retention is not required to reach this maximum owner count.
        time.sleep(.25)
        self.snapshot("paused_streaming_readers:at_capacity")
        started = time.monotonic()
        for job in jobs:
            assert self.cancel(job)["joined"]
        elapsed = time.monotonic() - started
        self.until(lambda: self.status()["request_handles"] == 0 and self.active() == 0,
                   "paused streaming owners did not retire")
        self.snapshot("paused_streaming_readers:cancelled")
        return dict(handles=maximum, queue_chunks_per_response=4, wire_chunk_bytes=65536,
                    extra_request_no_target_effect=True, cancel_seconds=elapsed)

    def failed_stream(self, url):
        job = self.stream_begin(dict(url=url, method="GET", headers=[], body=""))["id"]
        count, failed = 0, False
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            value = self.stream_read(job)
            if value["pending"]:
                time.sleep(.02)
                continue
            event = value["event"]
            assert event["type"] != "finished", "invalid response was reported complete"
            if event["type"] == "failed":
                failed = True
                break
            if event["type"] == "chunk":
                size = len(base64.b64decode(event["body"], validate=True))
                assert size <= 65536
                count += size
                assert count <= MAX_BODY
        assert failed, "failed streaming response did not reach its terminal event"
        return dict(bytes_before_failure=count, failed_without_normal_finish=True)

    def upstream_budget(self):
        self.samples.phase = "healthy_upstream_paused_consumer"
        job = self.stream_begin(dict(url=self.target.url + f"measure-body?size={NEAR_LIMIT}",
                                    method="GET", headers=[], body=""))["id"]
        def head_received():
            value = self.stream_read(job)
            if value["pending"]:
                return False
            assert value["event"]["type"] == "head"
            return True
        self.until(head_received, "healthy upstream did not deliver response headers")
        # Exceed the existing single-target-read timeout while only the content
        # consumer is paused. This does not change any SDK/controller deadline.
        time.sleep(17)
        count, finished = 0, False
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            value = self.stream_read(job)
            if value["pending"]:
                time.sleep(.02)
                continue
            event = value["event"]
            assert event["type"] != "failed", dict(bytes=count, symptom="healthy upstream expired while downstream was paused")
            if event["type"] == "finished":
                finished = True
                break
            assert event["type"] == "chunk"
            body = base64.b64decode(event["body"], validate=True)
            assert body == b"A" * len(body)
            count += len(body)
        assert finished and count == NEAR_LIMIT
        started = time.monotonic()
        total = self.failed_stream(self.target.url + "pending-stream")
        total_seconds = time.monotonic() - started
        assert 29 <= total_seconds < 35, total_seconds
        started = time.monotonic()
        stalled = self.failed_stream(self.target.url + "pending")
        read_seconds = time.monotonic() - started
        assert 14 <= read_seconds < 20, read_seconds
        return dict(paused_consumer_seconds=17, exact_bytes=count, upstream_had_no_delays=True,
                    downstream_pause_did_not_spend_upstream_budget=True,
                    cumulative_upstream_wait_seconds=total_seconds, cumulative_wait_failure=total,
                    single_stalled_read_seconds=read_seconds, stalled_read_failure=stalled)

    def scenario(self):
        self.freeze_source(Path(__file__).with_name("web_content_gateway.py"))
        configure_local_resources(self, self.args, owner_factory=register_process)
        self.memory, self.pages, self.overruns = [], {}, []
        target = self.target = CostTarget(self)
        target.deliveries = []
        target.first_chunk_release = threading.Event()
        provider = OwnedNode(self, "provider")
        provider.call("web_enable", targets=[target.url])
        self.consumer = None
        if self.args.mode == "native":
            consumer = self.consumer = self.member(provider, "consumer")
            lock = threading.Lock()
            def call(operation, **arguments):
                with lock:
                    return consumer.call(operation, **arguments)
            self.status = lambda: call("web_status")
            self.active = lambda: self.status()["active_flows"]
            self.begin = lambda request: call("web_begin", address=provider.address, **request)
            self.result = lambda identifier: call("web_result", job=identifier)
            self.cancel = lambda identifier: call("web_cancel", job=identifier)
            self.stream_begin = lambda request: call("web_response_begin", address=provider.address, **request)
            self.stream_read = lambda identifier: call("web_response_read", job=identifier)
            self.reject_stream = lambda url: call("web_response_begin", address=provider.address, url=url, ok=False)
            callbacks = dict(begin=self.begin, result=self.result, cancel=self.cancel,
                             stream_begin=self.stream_begin, stream_read=self.stream_read)
            request = lambda arguments: call("web_open", address=provider.address, **arguments)
        else:
            adapter = BrowserWebRequests(provider.identity)
            callbacks, request = adapter.callbacks, adapter.request
        gateway = self.gateway = ContentGateway(target.url + "measure-page", request, self.private, self.nodes,
                                                browser_origins=True, http_callbacks=callbacks)
        gateway.record = lambda operation, result: self.record("controller", operation, result)
        browser = self.browser = WebBrowser(self, self.args, gateway)
        assert not browser.call("open")["browserSandboxDisabledByHarness"]
        if self.args.mode == "browser":
            adapter.bind(browser)
            invitation = self.private / "browser-invitation"
            provider.call("issue_precode", path=str(invitation), seconds=600, max_uses=1)
            browser.call("start", "join", self.configuration, invitation.read_text())
            assert browser.call("request_join", False) == "Complete"
            browser.call("sync_services", provider.identity)
            self.status = lambda: browser.call("web_status")
            self.active = lambda: self.status()["active_operations"]
            self.begin, self.result, self.cancel = adapter.begin, adapter.result, adapter.cancel
            self.stream_begin, self.stream_read = adapter.begin_response, adapter.read_response
            self.reject_stream = lambda url: browser.call("begin_web_response", provider.identity,
                json.dumps(dict(url=url, method="GET", headers=[], body="")), ok=False)

        def denied(url):
            if self.consumer is not None:
                return self.consumer.call("web_open", address=provider.address, url=url, ok=False)
            return browser.call("request_web", provider.identity,
                                json.dumps(dict(url=url, method="GET", headers=[], body="")), ok=False)

        self.read_durations = []
        original_read = self.stream_read
        def timed_read(identifier):
            started = time.monotonic()
            try:
                return original_read(identifier)
            finally:
                self.read_durations.append(time.monotonic() - started)
        self.stream_read = callbacks["stream_read"] = timed_read

        initial = browser.call("web_memory_snapshot")
        processes = {"browser:" + str(row["id"]): row["id"] for row in initial["browserProcesses"]}
        processes.update(content_gateway_host=os.getpid(), browser_rpc_host=browser.process.pid)
        if self.consumer is not None:
            processes["native_consumer"] = self.consumer.process.pid
        self.samples = ResidentSamples(processes)
        try:
            if self.args.case == "upstream-budget":
                self.measurement = dict(upstream_budget=self.upstream_budget())
                return
            if self.args.case == "retained-responses":
                legacy = self.legacy_retention(self.status()["max_request_handles"])
                self.measurement = dict(mode=self.args.mode, near_limit_body_bytes=NEAR_LIMIT,
                    memory=self.memory, raw_rss_samples=self.samples.samples,
                    original_60s_observation_overruns=self.overruns, **legacy)
                return
            self.page("ordinary_page", 1, 1024)
            self.page("slow_response", 1, 1024 * 1024, delay=1000)
            self.page("first_byte_before_target_completion", 1, 1024 * 1024, hold=True)
            self.page("parallel_near_limit_page", 8, NEAR_LIMIT)
            maximum = self.status()["max_request_handles"]
            streams = self.paused_streams(maximum)
            legacy = {} if self.args.case == "page-delivery" else self.legacy_retention(maximum)
            pending = self.begin(dict(url=target.url + f"measure-body?size={NEAR_LIMIT}&delay=1000",
                                      method="GET", headers=[], body=""))["id"]
            self.until(lambda: self.active() > 0, "pending cancellation prerequisite")
            assert self.cancel(pending)["joined"]
            self.until(lambda: self.active() == 0 and provider.call("web_status")["active_flows"] == 0,
                       "cancelled response left active owners")
            self.snapshot("pending_response:cancelled")
            outside = WebTarget(self)
            denied(outside.url)
            assert outside.requests == [], "provider target scope was bypassed"
            stream_denied = self.failed_stream(outside.url)
            assert outside.requests == [], "streaming bypassed provider target scope"
            denied(target.url + f"measure-body?size={MAX_BODY+1}")
            stream_oversize = self.failed_stream(target.url + f"measure-body?size={MAX_BODY+1}")
            self.until(lambda: self.active() == 0 and provider.call("web_status")["active_flows"] == 0,
                       "oversized response left active owners")
            self.measurement = dict(mode=self.args.mode, near_limit_body_bytes=NEAR_LIMIT,
                pages=self.pages, memory=self.memory, raw_rss_samples=self.samples.samples,
                completed_and_pending_cancellation_joined=True,
                unauthorized_target_no_effect=True, oversized_response_rejected=True,
                paused_streaming_readers=streams, content_read_while_target_held=True,
                streaming_denied_target=stream_denied, streaming_oversize=stream_oversize,
                stream_read_rpc_seconds=self.read_durations,
                original_60s_observation_overruns=self.overruns, **legacy)
        finally:
            self.samples.close()
            self.record("controller", "web_consumption_measurement", getattr(self, "measurement", dict(memory=self.memory, pages=self.pages)))
            (self.output / "measurement.json").write_text(json.dumps(getattr(self, "measurement", dict(memory=self.memory, pages=self.pages)), indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["binary", "source-receipt", "output", "relay-binary", "relay-receipt", "package", "browser-receipt"]:
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--chromium", type=Path, default=Path("/home/js/.cache/ms-playwright/chromium-1243/chrome-linux64/chrome"))
    parser.add_argument("--mode", choices=["native", "browser"], required=True)
    parser.add_argument("--case", default="consumption-cost")
    parser.add_argument("--observe-completion", action="store_true",
                        help="Record any original 60s window overrun, then separately observe completion for up to another 60s")
    ConsumptionRunner(parser.parse_args()).run()
