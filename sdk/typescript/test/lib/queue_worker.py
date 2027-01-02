#!/usr/bin/python3
"""Deterministic mock uat-worker for testing the Node SDK against the real native v3 queue client.

Speaks the UAT/2 length-prefixed JSON protocol on fd 0 (native binds socket to stdin and
clears env). Per-run settings come from uat-worker-config.json beside this executable.
"""
import json
import os
import select
import time

HELLO = b"UAT/2\n"
BASE_INPUT_ID = (1 << 53) + 1000
TERMINAL_STATES = ("completed", "failed", "cancelled", "interrupted", "unexecuted")

CFG_PATH = os.path.join(os.path.dirname(os.path.realpath(__file__)), "uat-worker-config.json")
with open(CFG_PATH, "r", encoding="utf-8") as _f:
    _CFG = json.load(_f)

LOG_PATH = _CFG.get("logPath", "")
STATE_PATH = _CFG.get("statePath", "")
SCENARIO = _CFG.get("scenario", "concurrent-routing")


def log_event(event_name, **fields):
    if not LOG_PATH:
        return
    rec = {"pid": os.getpid(), "event": event_name}
    rec.update(fields)
    data = (json.dumps(rec, separators=(",", ":")) + "\n").encode()
    fd = os.open(LOG_PATH, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
    try:
        os.write(fd, data)
    finally:
        os.close(fd)


def write_all(fd, data):
    view = memoryview(data)
    while view:
        n = os.write(fd, view)
        view = view[n:]


def send(obj):
    body = json.dumps(obj, separators=(",", ":")).encode()
    write_all(0, len(body).to_bytes(4, "big") + body)


def make_usage(model_calls=1, total_tokens=15):
    return {
        "usage": {
            "model_calls": model_calls,
            "input_tokens": 10,
            "output_tokens": 5,
            "reasoning_tokens": 0,
            "cache_read_tokens": 0,
            "cache_write_tokens": 0,
            "total_tokens": total_tokens,
            "cost_usd": 0.6,
            "usage_reports": 1,
            "unpriced_reports": 0,
            "unreported_calls": 0,
        },
        "exceeded": None,
    }


def make_record(input_id, kind, state, status, text=None, reason=None, absorbed_by=None, budget=None, orphaned=False):
    return {
        "input_id": str(input_id),
        "kind": kind,
        "state": state,
        "status": status,
        "absorbed_by": absorbed_by,
        "text": text,
        "reason": reason,
        "budget": budget,
        "output_schema": None,
        "start_sequence": 1,
        "end_sequence": 2,
        "orphaned": orphaned,
    }


def load_state():
    if STATE_PATH and os.path.exists(STATE_PATH):
        with open(STATE_PATH, "r", encoding="utf-8") as f:
            return json.load(f)
    return {}


def save_state(tasks):
    if STATE_PATH:
        tmp = STATE_PATH + ".tmp." + str(os.getpid())
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(tasks, f)
        os.replace(tmp, STATE_PATH)


def main():
    write_all(0, HELLO)
    stream_in = bytearray()

    def read_open():
        while True:
            while len(stream_in) >= 4:
                n = int.from_bytes(stream_in[:4], "big")
                if len(stream_in) >= 4 + n:
                    raw = bytes(stream_in[4:4 + n])
                    del stream_in[:4 + n]
                    return json.loads(raw)
            r, _, _ = select.select([0], [], [], 3.0)
            if not r:
                os._exit(2)
            chunk = os.read(0, 65536)
            if not chunk:
                os._exit(2)
            stream_in.extend(chunk)

    open_req = read_open()
    v3opts = open_req["v3"]
    if v3opts.get("queue") is not True:
        log_event("bad_open_missing_queue", opts=v3opts)
        os._exit(3)
    if v3opts.get("reconcile_only") and not v3opts.get("resume"):
        log_event("bad_reconcile_missing_resume")
        os._exit(3)

    session_id = v3opts.get("resume") or "queue-session-0001"
    send({"ReadyV3": session_id})
    log_event("opened", reconcile_only=bool(v3opts.get("reconcile_only")), resume=v3opts.get("resume"))

    tasks = load_state()
    ops = {}
    waiters = {}
    timers = []
    next_seq = 1
    next_req = 5000
    pair_main = [None]

    def new_req():
        nonlocal next_req
        next_req += 1
        return next_req

    def emit_request(op, kind, payload):
        req = new_req()
        o = ops[op]
        o["pending"] = {"request": req, "kind": kind}
        send({"Request": {"id": op, "request": req, "kind": kind, "json": json.dumps(payload, separators=(",", ":"))}})

    def result_ok(cid, payload):
        send({"Result": {"id": cid, "result": {"Ok": json.dumps(payload, separators=(",", ":"))}}})

    def complete_op(o, state, status, text=None, reason=None, budget=None, extra=None):
        if o.get("finished"):
            return
        o["finished"] = True
        o["pending"] = None
        rec = make_record(
            o["input_id"], o["kind"], state, status,
            text=text, reason=reason, absorbed_by=o.get("absorbed_by"),
            budget=budget if budget is not None else o.get("budget"),
        )
        if extra:
            rec.update(extra)
        tasks[str(o["input_id"])] = rec
        o["record"] = rec
        send({"Task": {"id": o["op"], "status": status, "json": json.dumps(rec, separators=(",", ":"))}})
        ids_key = str(o["input_id"])
        for cid in waiters.pop(ids_key, []):
            result_ok(cid, rec)
        log_event("task_completed", op=o["op"], input_id=rec["input_id"], state=state, status=status)

    def pre_admission_final(op, status):
        o = ops[op]
        if o.get("finished"):
            return
        o["finished"] = True
        o["pending"] = None
        send({"Task": {"id": op, "status": status, "json": None}})
        log_event("pre_admission_final", op=op, status=status)

    def admit_op(o, input_id_int):
        o["input_id"] = input_id_int
        o["admitted"] = True
        o["stage"] = "running"
        send({"Accepted": {"id": o["op"], "input_id": input_id_int, "kind": o["kind"]}})
        tasks[str(input_id_int)] = make_record(input_id_int, o["kind"], "running", None)
        log_event("accepted", op=o["op"], input_id=str(input_id_int), kind=o["kind"])

    def on_input(msg):
        nonlocal next_seq
        body = msg["Input"]
        op = body["id"]
        kind = body.get("mode") or "prompt"
        text = "".join(b.get("text", "") for b in body.get("content", []) if b.get("type") == "text")
        o = {
            "op": op,
            "kind": kind,
            "text": text,
            "input_id": None,
            "admitted": False,
            "cancelled": False,
            "finished": False,
            "stage": "before_input",
            "pending": None,
            "seq": next_seq,
        }
        next_seq += 1
        ops[op] = o
        log_event("input", op=op, kind=kind, has_mode_field="mode" in body, text=text)

        if SCENARIO == "concurrent-routing":
            emit_request(op, "Hook", {"hook": "before_input", "text_blocks": 1, "image_blocks": 0})
        elif SCENARIO == "cancel-unread-and-queued":
            if "queued" in text:
                # Held unadmitted in worker queue; no ACCEPTED emitted until admitted.
                o["stage"] = "queued"
                return
            admit_op(o, BASE_INPUT_ID + o["seq"])
            if "running-approval" in text:
                emit_request(op, "Approval", {"name": "bash", "arguments": {"command": "sleep 30"}})
            elif "survivor" in text:
                timers.append((time.monotonic() + 0.05, lambda o=o: complete_op(
                    o, "completed", 0, text="survivor-done"
                )))
            # Other running tasks run until cancelled.
        elif SCENARIO == "steer-absorb":
            admit_op(o, BASE_INPUT_ID + o["seq"])
            if kind == "steer":
                o["absorbed_by"] = str(BASE_INPUT_ID + 1)
                tasks[str(o["input_id"])] = make_record(
                    o["input_id"], "steer", "absorbed", None, absorbed_by=o["absorbed_by"]
                )
                timers.append((time.monotonic() + 0.12, lambda o=o: complete_op(
                    o, "completed", 0, text="steered-answer", budget=make_usage(2, 30)
                )))
            else:
                timers.append((time.monotonic() + 0.05, lambda o=o: complete_op(
                    o, "completed", 0, text="steered-answer", budget=make_usage(2, 30)
                )))
        elif SCENARIO == "absorb-cancel-isolation":
            if kind == "steer":
                m = pair_main[0]
                admit_op(o, BASE_INPUT_ID + o["seq"])
                o["absorbed_by"] = str(m["input_id"])
                o["stage"] = "absorbed"
                tasks[str(o["input_id"])] = make_record(
                    o["input_id"], "steer", "absorbed", None, absorbed_by=o["absorbed_by"]
                )
                log_event("steer_absorbed", op=op, input_id=str(o["input_id"]), main_input_id=o["absorbed_by"])
            elif "pair-main" in text:
                admit_op(o, BASE_INPUT_ID + o["seq"])
                pair_main[0] = o
                o["stage"] = "callback"
                emit_request(op, "Callback", {"name": "lookup_ticket", "arguments": {"id": 1}})
                log_event("pair_main_callback", op=op, input_id=str(o["input_id"]))
            elif "neighbor" in text:
                admit_op(o, BASE_INPUT_ID + o["seq"])
                timers.append((time.monotonic() + 0.08, lambda o=o: complete_op(
                    o, "completed", 0, text="neighbor-ok-" + str(o["input_id"])
                )))
        elif SCENARIO == "reconcile-owner":
            admit_op(o, 5000000000000000001)
            tasks["5000000000000000002"] = make_record(5000000000000000002, "prompt", "pending", None)
            tasks["5000000000000000003"] = make_record(5000000000000000003, "prompt", "cancelled", 3)
            rec_abs = make_record(5000000000000000004, "steer", "absorbed", None, absorbed_by="5000000000000000001")
            tasks["5000000000000000004"] = rec_abs
            save_state(tasks)
            log_event("about_to_crash", op=op)
            timers.append((time.monotonic() + 0.15, lambda: os._exit(1)))

    def on_answer(msg):
        op = msg["id"]
        req = msg["request"]
        ans = msg["answer"]
        o = ops.get(op)
        log_event("answer", op=op, request=req, answer=ans)
        if o is None or o["finished"]:
            log_event("unexpected_answer_for_finished", op=op)
            return
        pend = o.get("pending")
        log_event("answer_kind", op=op, request=req, req_kind=pend["kind"] if pend else None)
        if pend is None or pend["request"] != req:
            log_event("mismatched_request_id", op=op, request=req)
            os._exit(4)
        o["pending"] = None
        stage = o["stage"]

        if stage == "before_input":
            allow = ans.get("Decision") is True
            if not allow:
                pre_admission_final(op, 9)
                return
            if o.get("cancelled"):
                pre_admission_final(op, 3)
                return
            admit_op(o, BASE_INPUT_ID + o["seq"])
            text = o["text"]
            if "need-approval" in text:
                o["stage"] = "approval"
                emit_request(op, "Approval", {
                    "name": "write",
                    "arguments": {"path": "task-" + str(o["input_id"]) + ".txt", "content": "v"},
                })
            elif "need-callback" in text:
                o["stage"] = "callback"
                emit_request(op, "Callback", {
                    "name": "lookup_ticket",
                    "arguments": {"ticket": str(o["input_id"])},
                })
            elif "state-interrupted" in text:
                complete_op(o, "interrupted", 2, reason="worker lease lost")
            elif "state-unexecuted" in text:
                complete_op(o, "unexecuted", 2, reason="prior turn failed")
            elif "state-failed" in text:
                complete_op(o, "failed", 2, reason="model failed")
            elif "plain" in text:
                budget = make_usage(1, 15) if "with-budget" in text else None
                o["budget"] = budget
                seq_no = o["seq"]
                send({"Update": {"id": op, "json": json.dumps({
                    "update": "persisted",
                    "event": {"sequence": seq_no, "kind": "assistant_text", "text": "chunk-" + str(op)},
                }, separators=(",", ":"))}})
                timers.append((time.monotonic() + 0.06, lambda o=o: complete_op(
                    o, "completed", 0, text="done-" + str(o["input_id"]), budget=o.get("budget")
                )))
        elif stage == "approval":
            allow = ans.get("Decision") is True
            if allow:
                complete_op(o, "completed", 0, text="approved-" + str(o["input_id"]))
            else:
                complete_op(o, "failed", 2, reason="approval_denied")
        elif stage == "callback":
            if "Success" in ans:
                content = ans["Success"]["content"]
                b = make_usage(1, 20) if SCENARIO == "absorb-cancel-isolation" else None
                complete_op(o, "completed", 0, text="callback-saw:" + content, budget=b)
                if SCENARIO == "absorb-cancel-isolation":
                    for st in list(ops.values()):
                        if st["kind"] == "steer" and not st["finished"] and st.get("absorbed_by") == str(o["input_id"]):
                            complete_op(st, "completed", 0, text=o["record"]["text"], budget=b)
            else:
                complete_op(o, "failed", 2, reason="callback_error")

    def on_command(msg):
        cid = msg["id"]
        c = msg["command"]
        log_event(
            "command",
            cid=cid,
            command=c,
            command_id_types=[type(v).__name__ for k, v in c.items() if k.endswith("id") and v is not None],
            non_string_ids=sum(1 for k, v in c.items() if k.endswith("id") and v is not None and not isinstance(v, str)),
        )
        op_name = c["op"]

        if op_name == "get":
            rec = tasks.get(c["input_id"])
            result_ok(cid, rec)
        elif op_name == "wait":
            rec = tasks.get(c["input_id"])
            if rec is None:
                result_ok(cid, None)
            elif SCENARIO == "reconcile-handle" and rec["state"] not in TERMINAL_STATES:
                orphan_rec = dict(rec, orphaned=True)
                result_ok(cid, orphan_rec)
            elif rec["state"] in TERMINAL_STATES or rec.get("orphaned"):
                result_ok(cid, rec)
            else:
                waiters.setdefault(c["input_id"], []).append(cid)
                log_event("wait_deferred", cid=cid, input_id=c["input_id"])
        elif op_name == "list":
            after = int(c["after_input_id"]) if c.get("after_input_id") is not None else -1
            limit = c.get("limit", 50)
            ids = sorted((k for k in tasks.keys() if int(k) > after), key=int)
            page_ids = ids[:limit]
            page = [tasks[k] for k in page_ids]
            next_after = page_ids[-1] if page_ids else c.get("after_input_id")
            result_ok(cid, {"tasks": page, "next_after": next_after, "has_more": len(ids) > limit})
        elif op_name == "cancel":
            if SCENARIO == "reconcile-handle":
                send({"Result": {"id": cid, "result": {"Err": 1}}})
                return
            target_op = None
            if c.get("op_id") is not None:
                target_op = int(c["op_id"])
                o = ops.get(target_op)
            else:
                o = None
                for cand in ops.values():
                    if cand["input_id"] is not None and str(cand["input_id"]) == c["input_id"]:
                        o = cand
                        target_op = cand["op"]
                        break
            if o is not None and o["admitted"]:
                resp_id = str(o["input_id"])
                absorbed_by = o.get("absorbed_by")
            elif o is None and c.get("input_id") in tasks:
                resp_id = c["input_id"]
                absorbed_by = tasks[resp_id].get("absorbed_by")
            else:
                resp_id = None
                absorbed_by = None
            if SCENARIO == "absorb-cancel-isolation" and o is not None and o.get("absorbed_by"):
                # Absorbed steer reports its main ID without cancelling it or the main task.
                result_ok(cid, {"input_id": o["absorbed_by"], "absorbed_by": o["absorbed_by"]})
                log_event("absorbed_steer_cancel_reported", op=o["op"], main_input_id=o["absorbed_by"])
                return
            result_ok(cid, {"input_id": resp_id, "absorbed_by": absorbed_by})
            if o is not None and not o["finished"]:
                o["cancelled"] = True
                o["pending"] = None
                log_event("cancel_applied", op=o["op"], admitted=o["admitted"], via="op_id" if c.get("op_id") else "input_id")
                if o["admitted"]:
                    complete_op(o, "cancelled", 3)
                else:
                    pre_admission_final(o["op"], 3)
        elif op_name == "reconcile":
            if SCENARIO != "reconcile-handle":
                send({"Result": {"id": cid, "result": {"Err": 1}}})
                return
            for key, rec in tasks.items():
                st = rec["state"]
                if st in ("running", "absorbed"):
                    rec["state"] = "interrupted"
                    rec["status"] = 2
                    rec["reason"] = "orphaned work interrupted by reconcile"
                elif st in ("pending", "queued"):
                    rec["state"] = "unexecuted"
                    rec["status"] = 2
                    rec["reason"] = "queued work never executed"
            save_state(tasks)
            log_event("reconciled", count=len(tasks))
            result_ok(cid, {"reconciled": True})
        else:
            send({"Result": {"id": cid, "result": {"Err": 1}}})

    def handle_inbound(msg):
        if msg == "Close":
            log_event("close_control_received")
            for o in list(ops.values()):
                if not o["finished"]:
                    if o["admitted"]:
                        complete_op(o, "cancelled", 3, reason="session close")
                    else:
                        pre_admission_final(o["op"], 3)
            send("Closed")
            log_event("closed_sent")
            save_state(tasks)
            os._exit(0)
        if isinstance(msg, dict):
            if "Input" in msg:
                on_input(msg)
            elif "Answer" in msg:
                on_answer(msg["Answer"])
            elif "Command" in msg:
                cm = msg["Command"]
                on_command({"id": cm["id"], "command": cm["command"]})
            elif "Cancel" in msg:
                log_event("unexpected_v2_style_cancel_control", cancel=msg["Cancel"])

    os.set_blocking(0, False)
    deadline = time.monotonic() + 30.0
    while time.monotonic() < deadline:
        now = time.monotonic()
        due = [fn for t, fn in timers if t <= now]
        timers[:] = [(t, fn) for t, fn in timers if t > now]
        for fn in due:
            fn()

        r, _, _ = select.select([0], [], [], 0.003)
        if r:
            chunk = os.read(0, 65536)
            if not chunk:
                log_event("eof_before_close")
                os._exit(0)
            stream_in.extend(chunk)
            while len(stream_in) >= 4:
                n = int.from_bytes(stream_in[:4], "big")
                if len(stream_in) < 4 + n:
                    break
                raw = bytes(stream_in[4:4 + n])
                del stream_in[:4 + n]
                handle_inbound(json.loads(raw))

    log_event("scenario_time_limit_exceeded")
    os._exit(5)


if __name__ == "__main__":
    import traceback
    try:
        main()
    except SystemExit:
        raise
    except BaseException:
        if LOG_PATH:
            with open(LOG_PATH + ".err", "a", encoding="utf-8") as _f:
                traceback.print_exc(file=_f)
        os._exit(70)
