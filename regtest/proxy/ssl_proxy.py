"""Relay for the regtest tests.

The browser (wasm) tests cannot call bitcoind, elementsd or LND directly:
none of them sends CORS headers, and LND's REST gateway uses a self-signed
certificate. The tests send their request here with the destination in
`X-Proxy-URL`, and this relays it.

It serves the regtest stack on this machine and nothing else: it listens on
loopback, relays only to the services in `TARGETS`, and answers only pages
served from this machine.
"""
import logging
import re
from urllib.parse import urlsplit

import requests
from flask import Flask, Response, json, request
from flask_cors import CORS

PORT = 51234

# The services the tests call through the relay (see tests/utils.rs), keyed by
# (scheme, host, port). The value says whether to verify the TLS certificate:
# LND's is self-signed.
TARGETS = {
    ('http', 'localhost', 18443): True,   # bitcoind RPC
    ('http', 'localhost', 18884): True,   # elementsd RPC
    ('https', 'localhost', 8081): False,  # LND REST
}

# The wasm test runner serves its page from a local port of its own choosing.
LOCAL_ORIGIN = re.compile(r'http://(localhost|127\.0\.0\.1|\[::1\])(:\d+)?\Z')

# The names this relay is reached by.
LOCAL_HOSTS = {f'localhost:{PORT}', f'127.0.0.1:{PORT}', f'[::1]:{PORT}'}

# Headers that describe the request to the relay rather than to the target.
SKIPPED_HEADERS = {'host', 'x-proxy-url', 'content-length'}

app = Flask(__name__)
CORS(app, origins=[LOCAL_ORIGIN])

# Configure logging
logging.basicConfig(level=logging.INFO)
logger = logging.getLogger(__name__)


def error(status, message, **extra):
    return Response(
        json.dumps({"error": message, **extra}),
        status=status,
        mimetype='application/json'
    )


def resolve_target(target_url):
    """Returns `(url, verify)` for a URL on one of `TARGETS`, or `None`.

    The URL handed to `requests` is rebuilt from the matched target plus the
    caller's path and query, so the destination is always the one matched.
    """
    try:
        parts = urlsplit(target_url)
        key = (parts.scheme, parts.hostname, parts.port)
    except ValueError:
        return None

    if key not in TARGETS:
        return None
    if parts.path and not parts.path.startswith('/'):
        return None

    scheme, host, port = key
    url = f'{scheme}://{host}:{port}{parts.path}'
    if parts.query:
        url = f'{url}?{parts.query}'
    return url, TARGETS[key]


@app.before_request
def local_requests_only():
    if request.host not in LOCAL_HOSTS:
        return error(403, "Host not allowed")

    origin = request.headers.get('Origin')
    if origin is not None and not LOCAL_ORIGIN.match(origin):
        return error(403, "Origin not allowed")

    return None


@app.route('/proxy', methods=['GET', 'POST', 'PUT', 'DELETE'])
def proxy_request():
    target_url = request.headers.get('X-Proxy-URL')

    if not target_url:
        return error(400, "No target URL provided")

    target = resolve_target(target_url)
    if target is None:
        return error(403, "Target not allowed")
    url, verify = target

    try:
        # Log the method and the target only.
        logger.info(f"Proxy request: {request.method} {url}")

        # Prepare headers, excluding the ones meant for the relay
        headers = {
            key: value for (key, value) in request.headers
            if key.lower() not in SKIPPED_HEADERS
        }

        # Prepare request arguments
        kwargs = {
            'method': request.method,
            'url': url,
            'headers': headers,
            'verify': verify,
            'allow_redirects': False
        }

        # Add data for methods that support it
        if request.method in ['POST', 'PUT']:
            # Try to parse request data as JSON if possible
            request_json = request.get_json(silent=True)
            if request_json:
                kwargs['json'] = request_json
            else:
                kwargs['data'] = request.get_data()

        # Make the request
        try:
            response = requests.request(**kwargs)
        except Exception as request_error:
            logger.error(f"Request error: {request_error}")
            return error(
                500,
                "Failed to make request to target service",
                details=str(request_error)
            )

        return Response(
            response.text,
            status=response.status_code,
            mimetype='application/json'
        )

    except Exception as e:
        logger.error(f"Unexpected error: {e}")
        return error(500, str(e))


if __name__ == '__main__':
    app.run(host='127.0.0.1', port=PORT)
