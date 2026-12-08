"""`POST /v2/quote` with either side fixed, through the generated UniFFI surface."""

import asyncio
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import kaleidoswap as sdk

requests = []
answer = {}


class Maker(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests.append((self.path, body))
        data = json.dumps(answer).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *_args):
        pass


def quote(from_amount, to_amount):
    return {
        "pairId": "BTC@LN/BTC@L1",
        "fromAmount": from_amount,
        "toAmount": to_amount,
        "grossOutput": to_amount + 683,
        "fees": {"protocol": 0, "network": 180, "swap": 503, "total": 683},
        "rate": 1.0,
        "hash": "ab" * 32,
        "validUntil": 1800000000,
    }


async def run():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Maker)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        client = sdk.SwapClient(f"http://127.0.0.1:{server.server_port}/v2", None)
        request = sdk.MakerQuoteRequest(
            swap_type=sdk.QuoteSwapType.REVERSE,
            pair_id="BTC@LN/BTC@L1",
            to_amount=100_000,
        )

        answer.update(quote(100_683, 100_000))
        response = await client.post_quote(request)
        assert response.from_amount == 100_683
        assert response.to_amount == 100_000
        assert response.fees.total == 683
        assert requests[-1] == (
            "/v2/quote",
            {"swapType": "reverse", "pairId": "BTC@LN/BTC@L1", "toAmount": 100_000},
        )

        # An answer that moves the fixed amount is refused.
        answer.update(quote(100_682, 99_999))
        try:
            await client.post_quote(request)
        except sdk.Error:
            pass
        else:
            raise AssertionError("a quote for another toAmount was accepted")

        # Exactly one amount is sent; a request with both never leaves.
        sent = len(requests)
        both = sdk.MakerQuoteRequest(
            swap_type=sdk.QuoteSwapType.REVERSE,
            pair_id="BTC@LN/BTC@L1",
            from_amount=100_683,
            to_amount=100_000,
        )
        try:
            await client.post_quote(both)
        except sdk.Error:
            pass
        else:
            raise AssertionError("a request with both amounts was sent")
        assert len(requests) == sent
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


asyncio.run(run())
