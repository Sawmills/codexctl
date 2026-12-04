#!/usr/bin/env python3
"""Synthetic external Codex protocol fixture; never used for live acceptance."""
import base64
import json
import os
import pathlib
import sys
import threading
import time

home = pathlib.Path(os.environ["CODEX_HOME"])
settings_path = home / "rpc-fixture.json"
if not settings_path.exists():
    settings_path = home.parent / "catalog-fixture.json"
if settings_path.exists():
    # Mutable fixture data stays private; the executable is checked in.
    settings = json.loads(settings_path.read_text())
    os.environ["CENTRAL_TEST_MODE_FILE"] = settings["mode_file"]
    os.environ["CENTRAL_TEST_REFRESH_COUNTER"] = settings["refresh_counter"]
auth_path = home / "auth.json"
access = None
waiting = False
pending_turn = None
definitive_rejection = False
billing_rotated = False
routing_rotated = False
limits_read = False

if "login" in sys.argv:
    pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).with_name("login-pid").write_text(str(os.getpid()))
    # Login writes a grant, but never reads accounts or refreshes credentials.
    mode = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text()
    if mode == "login-invalid-prompt":
        print("\033]52;unsupported\n", flush=True)
        while True:
            time.sleep(1)
    if mode == "login-prompt-gate":
        prompt_gate = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).with_name("login-prompt-release")
        while not prompt_gate.exists():
            time.sleep(0.02)
    print("1. Open this link in your browser and sign in to your account", flush=True)
    print("   https://auth.openai.com/codex/device", flush=True)
    print("\n2. Enter this one-time code (expires in 15 minutes)", flush=True)
    print("   TEST-LOGIN", flush=True)
    gate = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).with_name("login-release")
    while not gate.exists():
        time.sleep(0.02)
    auth_path.write_text(gate.read_text())
    auth_path.chmod(0o600)
    if mode == "login-error-after-save":
        sys.exit(1)
    if mode == "login-hold-after-save":
        gate.with_name("login-saved").write_text("saved")
        while not gate.with_name("login-exit").exists():
            time.sleep(0.02)
    sys.exit(0)


def send(value):
    print(json.dumps(value), flush=True)


def complete():
    send({"method": "item/completed", "params": {"threadId": "central-thread", "item": {"type": "agentMessage", "text": "CENTRAL_OK"}}})
    send({"method": "turn/completed", "params": {"threadId": "central-thread", "turn": {"id": "central-turn", "status": "completed"}}})


def tokens(auth):
    return auth.get("tokens", auth)


def increment(counter):
    # Background owners update counters while the HTTP test polls them.
    temporary = counter.with_name(f"{counter.name}.{os.getpid()}.tmp")
    temporary.write_text(str(int(counter.read_text()) + 1))
    temporary.replace(counter)


def rotate(plan_change=False):
    auth = json.loads(auth_path.read_text())
    old = tokens(auth)["access_token"]
    payload = json.loads(base64.urlsafe_b64decode(old.split(".")[1] + "=="))
    mode = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text()
    if mode == "disconnect" or (mode == "hold" and payload.get("sub") == "alex-login"):
        pathlib.Path(os.environ["CENTRAL_TEST_REFRESH_COUNTER"]).with_name("refresh-started").write_text("started")
    if mode == "hold" and payload.get("sub") == "alex-login":
        release = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).with_name("release")
        deadline = time.monotonic() + 10
        while not release.exists() and time.monotonic() < deadline:
            time.sleep(0.01)
    if mode in ["slow", "disconnect", "late-error"]:
        time.sleep(0.2)
    if mode == "gain-uid":
        payload["https://api.openai.com/auth"]["chatgpt_user_id"] = "learned-uid"
    if mode == "identity" or (mode == "identity-nonzero" and payload.get("sub") == "same-login"):
        payload["sub"] = "different-login"
    if plan_change:
        payload["https://api.openai.com/auth"]["chatgpt_plan_type"] = "business"
    if mode == "refresh-extends-expiry" or (mode == "canary-routing-fence" and tokens(auth)["account_id"] == "synthetic-seat"):
        payload["exp"] = 4102444800
    payload["generation"] = payload.get("generation", 0) + 1
    payload["iat"] = 2000000000 + payload["generation"]
    body = base64.urlsafe_b64encode(json.dumps(payload).encode()).decode().rstrip("=")
    if mode != "refresh-only":
        tokens(auth)["access_token"] = "eyJhbGciOiJub25lIn0." + body + "."
    tokens(auth)["refresh_token"] = "synthetic-rotated-refresh"
    if mode == "refresh-only":
        counter = pathlib.Path(os.environ["CENTRAL_TEST_REFRESH_COUNTER"])
        tokens(auth)["refresh_token"] = "synthetic-only-refresh-" + str(int(counter.read_text()) + 1)
    auth_path.write_text(json.dumps(auth))
    auth_path.chmod(0o600)
    counter = pathlib.Path(os.environ["CENTRAL_TEST_REFRESH_COUNTER"])
    increment(counter)
    if mode == "break-key":
        pathlib.Path(os.environ["CENTRAL_TEST_KEY_FILE"]).unlink()


for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    params = message.get("params", {})
    result = {}
    if method == "initialize":
        launch_counter = os.environ.get("CENTRAL_TEST_LAUNCH_COUNTER")
        if launch_counter:
            counter = pathlib.Path(launch_counter)
            delay = counter.with_name("counter-write-delay")
            if delay.exists():
                next_count = str(int(counter.read_text()) + 1)
                with counter.open("w") as output:
                    time.sleep(float(delay.read_text()))
                    output.write(next_count)
            else:
                increment(counter)
        mode_path = os.environ.get("CENTRAL_TEST_MODE_FILE")
        mode = pathlib.Path(mode_path).read_text() if mode_path else ""
        if mode == "respawn-launch-fail-once":
            marker = pathlib.Path(mode_path).with_name("launch-failed")
            if not marker.exists():
                marker.write_text("failed")
                sys.exit(1)
        if os.environ.get("CENTRAL_TEST_OWNER_CWD_FILE"):
            pathlib.Path(os.environ["CENTRAL_TEST_OWNER_CWD_FILE"]).write_text(os.getcwd())
        if mode == "add-startup-hold" or (mode in ["startup-hold", "startup-hold-error"] and tokens(json.loads(auth_path.read_text()))["account_id"] == "synthetic-seat") or (mode == "canary-routing-fence" and tokens(json.loads(auth_path.read_text()))["account_id"] == "control-seat"):
            pathlib.Path(mode_path).with_name("initialize-started").write_text("started")
            deadline = time.monotonic() + 75
            while not pathlib.Path(mode_path).with_name("release-initialize").exists():
                if time.monotonic() >= deadline:
                    sys.exit(1)
                time.sleep(0.01)
        if auth_path.exists() and mode in ["startup", "startup-hold", "startup-hold-error", "startup-error", "startup-exit"]:
            rotate()
        if mode == "startup-exit":
            sys.exit(1)
        if mode in ["startup-error", "startup-hold-error"]:
            send({"id": message["id"], "error": {"code": -32000, "message": "synthetic initialize failure"}})
            continue
        result = {"userAgent": "synthetic-codex"}
    elif method == "account/read":
        force_counter = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).with_name("forced-refresh-count")
        if params.get("refreshToken") and force_counter.exists():
            increment(force_counter)
        after_limits, limits_read = limits_read, False
        if not params.get("refreshToken") and after_limits and pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text() == "routing-read-reused":
            # Only the routing read right after a usage read fails: it can
            # refresh too, and no other read path may report the reason.
            print("\x1b[2m2026-10-08T21:04:25.249445Z\x1b[0m \x1b[31mERROR\x1b[0m \x1b[2mcodex_login::auth::manager\x1b[0m\x1b[2m:\x1b[0m Failed to refresh token: Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.", file=sys.stderr, flush=True)
            send({"id":message["id"], "error":{"code":-32000,"message":"Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again."}})
            continue
        routing_mode = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text()
        structured_rejections = {
            "owner-session-ended": (401, "refresh_token_invalidated", "Your session has ended. Please sign in again."),
            "owner-refresh-reused": (401, "refresh_token_reused", "Synthetic reused grant."),
            "owner-refresh-expired": (401, "refresh_token_expired", "Synthetic expired grant."),
            "owner-refresh-revoked": (401, "refresh_token_revoked", "Synthetic revoked grant."),
            "owner-refresh-mismatch": (401, "account_mismatch", "Synthetic account mismatch."),
            "owner-refresh-invalid-grant": (400, "invalid_grant", "Synthetic invalid grant."),
            "owner-session-ended-message": (401, None, "Your session has ended. Please sign in again."),
            "owner-refresh-transient-code": (503, "refresh_token_invalidated", "Your session has ended. Please sign in again."),
            "owner-refresh-unknown-code": (401, "server_error", "Your session has ended. Please sign in again."),
            "owner-session-ended-bad-request": (400, None, "Your session has ended. Please sign in again."),
        }
        if routing_mode in structured_rejections:
            # Synthetic shape of the HQ 14:56Z refresh rejection, without live data.
            mode_file = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"])
            count = mode_file.with_name("native-read-count")
            count.write_text(str(int(count.read_text()) + 1))
            status, code, text = structured_rejections[routing_mode]
            error_code = "None" if code is None else f'Some("{code}")'
            status_text = {400: "400 Bad Request", 401: "401 Unauthorized", 503: "503 Service Unavailable"}[status]
            print(f'ERROR codex_login::auth::manager: Failed to refresh token \x1b[3mstatus\x1b[0m={status_text} detail=TokenErrorDetail {{ error_code: {error_code}, error_message: Some("{text}"), .. }}', file=sys.stderr, flush=True)
            send({"id":message["id"], "error":{"code":-32603,"message":"synthetic refresh rejection"}})
            continue
        if routing_mode == "owner-callback-write-hold":
            mode_file = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"])
            # Arrive after the native read deadline, during foreground settlement.
            time.sleep(10.25)
            callback_id = "synthetic-callback-" + "x" * 262144
            send({"id":callback_id,"method":"synthetic/request","params":{}})
            while not mode_file.with_name("native-release").exists():
                time.sleep(0.01)
            reply = json.loads(sys.stdin.readline())
            assert reply["id"] == callback_id and reply["error"]["code"] == -32601
            mode_file.with_name("callback-reply-complete").write_text("complete")
            rotate()
            send({"id":message["id"],"result":{"account":{"type":"chatgpt"},"workspaceRouting":{"chatgptAccountId":tokens(json.loads(auth_path.read_text()))["account_id"],"backendOrigin":"https://chatgpt.com","accountRoutingOverride":"NO_CONSTRAINT"}}})
            continue
        if routing_mode == "owner-late-rejection":
            mode_file = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"])
            count = mode_file.with_name("native-read-count")
            count.write_text(str(int(count.read_text()) + 1))
            if int(count.read_text()) == 1:
                def reject_later():
                    time.sleep(0.4)
                    print("Failed to refresh token: Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.", file=sys.stderr, flush=True)
                threading.Thread(target=reject_later, daemon=True).start()
                send({"id":message["id"], "error":{"code":-32603,"message":"synthetic delayed rejection evidence"}})
                continue
        if routing_mode == "owner-native-slow-once":
            marker = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).with_name("native-slow-started")
            if not marker.exists():
                marker.write_text("started")
                time.sleep(2)
        if routing_mode in ["owner-native-hold", "owner-native-hung-journal", "browser-verification-hold"]:
            mode_file = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"])
            pid_tmp = mode_file.with_name(f"native-pid.{os.getpid()}.tmp")
            pid_tmp.write_text(str(os.getpid()))
            os.replace(pid_tmp, mode_file.with_name("native-pid"))
            mode_file.with_name("native-started").write_text("started")
            if routing_mode == "owner-native-hung-journal":
                rotate()
            # Split a response across the deadline to exercise canceled reads.
            sys.stdout.write('{"id":' + str(message["id"]) + ',"result":')
            sys.stdout.flush()
            while not mode_file.with_name("native-release").exists():
                time.sleep(0.01)
            if routing_mode == "owner-native-hold":
                rotate()
            sys.stdout.write(json.dumps({"account":{"type":"chatgpt"},"workspaceRouting":{"chatgptAccountId":tokens(json.loads(auth_path.read_text()))["account_id"],"backendOrigin":"https://chatgpt.com","accountRoutingOverride":"NO_CONSTRAINT"}}) + '}\n')
            sys.stdout.flush()
            continue
        if routing_mode in ["owner-internal-once", "owner-stderr-once", "owner-rotate-error-once", "owner-internal-dead", "owner-internal-always", "owner-error-slow-exit"]:
            marker = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).with_name("native-error-sent")
            if routing_mode in ["owner-internal-always", "owner-error-slow-exit"] or not marker.exists():
                marker.write_text("one completed native error\n")
                if routing_mode == "owner-rotate-error-once":
                    rotate()
                data = {"private":"synthetic-private-native-data"}
                if routing_mode == "owner-stderr-once":
                    print('ERROR codex_login::auth::manager: Failed to refresh token status=503 Service Unavailable detail=synthetic-private-native-error-payload', file=sys.stderr, flush=True)
                else:
                    data["http_status"] = 503
                send({"id":message["id"], "error":{"code":-32603,"message":"synthetic-private-native-error-payload","data":data}})
                if routing_mode == "owner-internal-dead":
                    sys.exit(1)
                continue
        if not params.get("refreshToken") and (
            routing_mode == "unmarked-account-read-error"
            or (routing_mode == "unmarked-routing-read-error" and after_limits)
        ):
            send({"id":message["id"], "error":{"code":-32603,"message":"synthetic-private-native-error-payload"}})
            continue
        if not params.get("refreshToken") and (
            routing_mode == "routing-billing-change"
            or (routing_mode == "routing-billing-change-once" and not routing_rotated)
        ):
            rotate(plan_change=True)
            routing_rotated = True
        if pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text() == "notifications":
            for _ in range(1500):
                send({"method": "account/rateLimits/updated", "params": {}})
        if params.get("refreshToken"):
            mode = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text()
            if mode == "forced-refresh-invalid-grant":
                print("\x1b[2m2026-10-08T21:04:25.249445Z\x1b[0m \x1b[31mERROR\x1b[0m \x1b[2mcodex_login::auth::manager\x1b[0m\x1b[2m:\x1b[0m Failed to refresh token: Your access token could not be refreshed. Please log out and sign in again.", file=sys.stderr, flush=True)
                send({"id":message["id"], "error":{"code":-32000,"message":"Your access token could not be refreshed. Please log out and sign in again."}})
                continue
            partial_failure = mode == "partial-migration" and tokens(json.loads(auth_path.read_text())).get("account_id") == "bad-seat"
            invalid_grant = tokens(json.loads(auth_path.read_text())).get("refresh_token") == "synthetic-rejected-refresh"
            if mode == "rejected-success" and invalid_grant:
                definitive_rejection = True
                send({"id":message["id"],"result":{"account":None,"requiresOpenaiAuth":True}})
                continue
            if mode in ["error", "routing-error", "non-exportable"] or partial_failure or invalid_grant:
                definitive_rejection = mode != "routing-error"
                if mode == "error":
                    print("Failed to refresh token: Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.", file=sys.stderr, flush=True)
                send({"id": message["id"], "error": {"code": -32000, "message": "synthetic upstream rejection"}})
                continue
            if mode == "lease-loss-hold":
                pathlib.Path(os.environ["CENTRAL_TEST_REFRESH_COUNTER"]).with_name("refresh-started").write_text("started")
                release = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).with_name("release")
                while not release.exists():
                    time.sleep(0.01)
            if pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text() == "late-error":
                print("{invalid", flush=True)
            rotate()
        mode = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text()
        if mode in ["routing-policy-missing", "routing-policy-override", "routing-policy-wrong-code"]:
            text = "workspace routing discovery has invalid account routing override" if mode == "routing-policy-override" else "workspace routing discovery missing backend origin"
            code = -32000 if mode == "routing-policy-wrong-code" else -32603
            send({"id":message["id"], "error":{"code":code,"message":text}})
            continue
        saved = json.loads(auth_path.read_text())
        claims = json.loads(base64.urlsafe_b64decode(tokens(saved)["access_token"].split(".")[1] + "=="))
        account_id = tokens(saved).get("account_id") or saved.get("chatgpt_account_id") or claims.get("https://api.openai.com/auth", {}).get("chatgpt_account_id")
        result = {"account": {"type": "chatgpt"}, "workspaceRouting":{"chatgptAccountId":account_id, "backendOrigin":"https://chatgpt.com", "accountRoutingOverride":"NO_CONSTRAINT"}}
        if mode in ["routing-us", "routing-us_cr"]:
            result["workspaceRouting"]["accountRoutingOverride"] = mode.removeprefix("routing-")
        if mode == "routing-regional":
            result["workspaceRouting"]["backendOrigin"] = "https://regional.chatgpt.com"
        if mode == "routing-missing":
            result["workspaceRouting"] = None
        if mode == "canary-routing-fence" and after_limits and account_id == "synthetic-seat":
            result["workspaceRouting"]["backendOrigin"] = "https://regional.chatgpt.com"
    elif method == "getAuthStatus":
        mode = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text()
        if mode == "cached-status-hold":
            mode_file = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"])
            mode_file.with_name("cached-status-started").write_text("started")
            while not mode_file.with_name("native-release").exists():
                time.sleep(0.01)
        if mode == "cached-rotation":
            rotate()
        if mode == "cached-rejection" and tokens(json.loads(auth_path.read_text())).get("refresh_token") == "synthetic-rejected-refresh":
            definitive_rejection = True
        if mode == "startup-refresh-expired":
            # The cached-status call refreshes at owner start and is rejected.
            print("\x1b[2m2026-10-08T21:04:25.249445Z\x1b[0m \x1b[31mERROR\x1b[0m \x1b[2mcodex_login::auth::manager\x1b[0m\x1b[2m:\x1b[0m Failed to refresh token: Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.", file=sys.stderr, flush=True)
            definitive_rejection = True
        current = tokens(json.loads(auth_path.read_text()))["access_token"]
        result = {"authMethod":"chatgpt", "authToken":None if definitive_rejection else current, "requiresOpenaiAuth":True}
        if mode in ["non-exportable", "baseline-null"]:
            result = {"authMethod":None, "authToken":None, "requiresOpenaiAuth":True}
    elif method == "account/rateLimits/read":
        counter = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).with_name("limits-count")
        if counter.exists():
            increment(counter)
        mode = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text()
        limits_read = True
        if mode == "billing-policy-wrong-method":
            send({"id":message["id"], "error":{"code":-32603,"message":"workspace routing discovery missing backend origin"}})
            continue
        if mode == "billing-error-private":
            send({"id":message["id"], "error":{"code":-32000,"message":"synthetic-private-message","data":{"retryable":False,"synthetic-private-key":"synthetic-private-value"}}})
            continue
        if mode == "billing-eof":
            os.close(1)
            while os.read(0, 4096):
                pass
            sys.exit(0)
        if mode == "billing-error":
            send({"id":message["id"], "error":{"code":-32000,"message":"synthetic billing read failure"}})
            continue
        if mode in ["billing-error-marked", "billing-error-slow-exit"] or (mode == "billing-error-held-exit" and tokens(json.loads(auth_path.read_text()))["account_id"] == "synthetic-seat"):
            send({"id":message["id"], "error":{"code":-32000,"message":"synthetic billing read failure","data":{"retryable":True}}})
            continue
        if mode == "rpc-unhealthy":
            print("{invalid", flush=True)
            sys.exit(1)
        if mode == "refresh-reused-eof":
            print("Failed to refresh token: Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.", file=sys.stderr, flush=True)
            rotate()
            os.close(1)
            # EOF is visible while the child remains alive until stdin closes.
            while os.read(0, 4096):
                pass
            os._exit(0)
        if mode in ["refresh-reused", "refresh-reused-marked"]:
            # The real codex 0.161.0 stderr line (captured), then its answer.
            print("\x1b[2m2026-10-08T21:04:25.249445Z\x1b[0m \x1b[31mERROR\x1b[0m \x1b[2mcodex_login::auth::manager\x1b[0m\x1b[2m:\x1b[0m Failed to refresh token: Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.", file=sys.stderr, flush=True)
            error = {"code":-32000,"message":"Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again."}
            if mode == "refresh-reused-marked":
                error["data"] = {"retryable":True}
            send({"id":message["id"], "error":error})
            continue
        if mode == "billing-permanent-error":
            print("Failed to refresh token: Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.", file=sys.stderr, flush=True)
            send({"id":message["id"], "error":{"code":-32000,"message":"synthetic permanent billing rejection"}})
            continue
        if mode in ["billing-error-once", "rpc-unhealthy-once"]:
            marker = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).with_name("billing-failed")
            if not marker.exists():
                marker.write_text("failed")
                if mode == "billing-error-once":
                    send({"id":message["id"], "error":{"code":-32000,"message":"synthetic billing read failure"}})
                    continue
                print("{invalid", flush=True)
                sys.exit(1)
        if mode == "billing-hold":
            marker = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"])
            marker.with_name("billing-started").write_text("started")
            while not marker.with_name("release-billing").exists():
                time.sleep(0.01)
        if mode == "billing-slow":
            pathlib.Path(os.environ["CENTRAL_TEST_REFRESH_COUNTER"]).with_name("billing-started").write_text("started")
            time.sleep(6)
        if mode == "billing-rotation" and not billing_rotated:
            rotate()
            billing_rotated = True
        auth = json.loads(auth_path.read_text())
        payload = json.loads(base64.urlsafe_b64decode(tokens(auth)["access_token"].split(".")[1] + "=="))
        mode = pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text()
        if mode == "canary-routing-fence" and tokens(auth)["account_id"] == "synthetic-seat":
            rotate()
        result = {"rateLimits": {"planType":payload["https://api.openai.com/auth"].get("chatgpt_plan_type"), "primary":{"usedPercent":0,"windowDurationMins":300,"resetsAt":4102444800}, "credits":{"hasCredits": mode == "credits", "unlimited":False, "balance":"10" if mode == "credits" else "0"}}}
        if mode in ["closed-spend-cap", "open-spend-cap"]:
            result["rateLimits"]["spendControlReached"] = mode == "closed-spend-cap"
            result["rateLimits"]["credits"] = {"hasCredits":True,"unlimited":False,"balance":"10"}
        if mode in ["included-weekly", "exhausted-weekly", "credits"]:
            result["rateLimits"]["primary"] = {"usedPercent": 100 if mode == "exhausted-weekly" else 15, "windowDurationMins":10080,"resetsAt":4102444800}
            result["rateLimits"]["credits"] = {"hasCredits":True,"unlimited":False,"balance":"10"}
            result["rateLimits"]["spendControlReached"] = False
        if mode == "dashboard-unknown":
            result["rateLimits"]["primary"] = {"usedPercent":15}
        if mode == "used-95":
            result["rateLimits"]["primary"]["usedPercent"] = 95
        if mode in ["status-reset", "rate-distinct-reset"]:
            result["rateLimits"]["secondary"] = {"usedPercent":37,"windowDurationMins":10080,"resetsAt":4102444800}
        if mode == "status-weekly":
            result["rateLimits"]["secondary"] = {"usedPercent":37,"windowDurationMins":10080,"resetsAt":int(time.time()) + 302400}
        if mode == "rate-distinct-reset":
            result["rateLimits"]["primary"]["resetsAt"] = 4102440000
        if mode == "billing-late-change":
            rotate(plan_change=True)
        if mode.startswith("billing-routing-policy-"):
            rotate()
            pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).write_text(mode.removeprefix("billing-"))
    elif method == "account/login/start":
        access = params["accessToken"]
        result = {"type": "chatgptAuthTokens"}
    elif method == "thread/start":
        result = {"thread": {"id": "central-thread"}}
    elif method == "turn/start":
        if os.environ.get("CENTRAL_TEST_EARLY_CALLBACK"):
            pending_turn = message["id"]
        else:
            send({"id": message["id"], "result": {"turn": {"id": "central-turn"}}})
        send({"method": "account/chatgptAuthTokens/refresh", "id": 9001, "params": {"previousAccountId": "acct-central", "reason": "unauthorized"}})
        waiting = True
        continue
    elif method is None and waiting and message.get("id") == 9001:
        if "error" not in message:
            if pending_turn is not None:
                send({"id": pending_turn, "result": {"turn": {"id": "central-turn"}}})
            complete()
        waiting = False
        continue
    if "id" in message:
        send({"id": message["id"], "result": result})

if auth_path.exists() and pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text() == "exit-rotation":
    rotate()

if auth_path.exists() and pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).read_text() == "identity-nonzero":
    saved = json.loads(auth_path.read_text())
    claims = json.loads(base64.urlsafe_b64decode(tokens(saved)["access_token"].split(".")[1] + "=="))
    if claims.get("sub") == "different-login":
        sys.exit(1)

if os.environ.get("CENTRAL_TEST_EXIT_FILE"):
    pathlib.Path(os.environ["CENTRAL_TEST_EXIT_FILE"]).write_text("exited")

if mode == "billing-error-slow-exit":
    time.sleep(31)

if mode in ["owner-clean-slow-exit", "owner-error-slow-exit"]:
    time.sleep(2)

if mode == "billing-error-held-exit" and tokens(json.loads(auth_path.read_text()))["account_id"] == "synthetic-seat":
    while not pathlib.Path(os.environ["CENTRAL_TEST_MODE_FILE"]).with_name("release-exit").exists():
        time.sleep(0.01)
