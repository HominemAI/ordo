#!/usr/bin/env python3
"""People and their browsers, for the rotation rehearsal (rotate.sh).

Each person is a folder with a software passkey (passkey.py) and a session.
The calls are the ones the pages make.

Deployment people, at the identity service under the console's address:

    browser.py join DIR NAME INVITE_LINK     sign up by an invite link
    browser.py sign-in DIR                   a new session
    browser.py approve DIR LINK              approve the link `ordo login` opens
    browser.py token DIR                     a console token, after a reauth
    browser.py console DIR GET|POST PATH     a console call (/d/main/api/PATH),
                                             its body on stdin for POST

A person of the app, at the door:

    browser.py app-join DIR NAME             sign up with a passkey
    browser.py app-sign-in DIR               sign in; each prints the token

CONSOLE and DOOR (default http://localhost:8081 and :8080) are the addresses.
A refusal prints the service's answer and exits 1.
"""
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request

import passkey

CONSOLE = os.environ.get("CONSOLE", "http://localhost:8081")
IDENTITY = CONSOLE + "/identity"
DOOR = os.environ.get("DOOR", "http://localhost:8080")


def call(method, url, body=None, headers=None, origin=CONSOLE):
    """(the JSON answer, the session cookie it set or None)."""
    sent = {"Origin": origin, "Content-Type": "application/json", **(headers or {})}
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(url, data=data, headers=sent, method=method)
    try:
        with urllib.request.urlopen(request, timeout=300) as answer:
            text = answer.read().decode()
            cookie = (answer.headers.get("Set-Cookie") or "").split(";")[0] or None
    except urllib.error.HTTPError as e:
        sys.exit(f"{method} {url} answered {e.code}: {e.read().decode(errors='replace')}")
    except urllib.error.URLError as e:
        sys.exit(f"{method} {url} got no answer: {e.reason}")
    try:
        return (json.loads(text) if text else {}), cookie
    except ValueError:
        return {"text": text}, cookie


class Person:
    def __init__(self, folder):
        os.makedirs(folder, mode=0o700, exist_ok=True)
        self.key = os.path.join(folder, "passkey.json")
        self.jar = os.path.join(folder, "cookie")

    def post(self, path, body, signed=True):
        headers = {}
        if signed:
            with open(self.jar, encoding="utf-8") as f:
                headers["Cookie"] = f.read()
        answer, cookie = call("POST", IDENTITY + path, body, headers)
        if cookie:
            with open(self.jar, "w", encoding="utf-8") as f:
                f.write(cookie)
        return answer

    def join(self, name, link):
        who = {"secret": urllib.parse.urlsplit(link).fragment, "displayName": name}
        begun = self.post("/join/begin", who, signed=False)
        return self.post("/join/finish", {**who, **passkey.register(begun, self.key, CONSOLE)}, signed=False)

    def sign_in(self):
        begun = self.post("/sign-in/begin", {}, signed=False)
        return self.post("/sign-in/finish", passkey.sign(begun, self.key, CONSOLE), signed=False)

    def touch(self, **extra):
        begun = self.post("/touch/begin", {})
        return self.post("/touch/finish", {**passkey.sign(begun, self.key, CONSOLE), **extra})

    def approve(self, link):
        """What cli.js does: a reauth, then the code goes to this computer's port."""
        asked = dict(urllib.parse.parse_qsl(urllib.parse.urlsplit(link).query))
        self.touch()
        code = self.post("/cli/approve", {"codeChallenge": asked["code_challenge"]})["code"]
        back = urllib.parse.urlencode({"code": code, "state": asked["state"]})
        with urllib.request.urlopen(f"http://127.0.0.1:{int(asked['port'])}/callback?{back}", timeout=30):
            pass

    def token(self):
        return self.touch(aud="ordo-deployment:main")["token"]

    def app_finish(self, challenge, proof, **extra):
        wire = {"method": "passkey", "kind": proof, "challenge": challenge["challenge"]}
        names = {"credentialId": "credential_id", "clientDataJSON": "client_data_json",
                 "authenticatorData": "authenticator_data", "signature": "signature",
                 "attestationObject": "attestation_object"}
        wire.update({names[k]: v for k, v in challenge.items() if k in names})
        return call("POST", DOOR + "/auth/complete", {**wire, **extra}, origin=DOOR)[0]["token"]

    def app_join(self, name):
        begun = call("POST", DOOR + "/auth/register", {"method": "passkey", "display": name}, origin=DOOR)[0]
        begun["rp"] = {"id": begun["rp_id"]}
        return self.app_finish(passkey.register(begun, self.key, DOOR), "passkey_registration", display=name)

    def app_sign_in(self):
        begun = call("POST", DOOR + "/auth/begin", {"method": "passkey"}, origin=DOOR)[0]
        return self.app_finish(passkey.sign(begun, self.key, DOOR), "passkey_assertion")


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    act, person, rest = sys.argv[1], Person(sys.argv[2]), sys.argv[3:]
    if act == "join":
        print(person.join(*rest)["person"])
    elif act == "sign-in":
        print(person.sign_in()["person"])
    elif act == "approve":
        person.approve(*rest)
    elif act == "token":
        print(person.token())
    elif act == "console":
        method, path = rest
        body = json.load(sys.stdin) if method == "POST" else None
        headers = {"Authorization": f"Bearer {person.token()}"}
        print(json.dumps(call(method, f"{CONSOLE}/d/main/api/{path}", body, headers)[0]))
    elif act == "app-join":
        print(person.app_join(*rest))
    elif act == "app-sign-in":
        print(person.app_sign_in())
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
