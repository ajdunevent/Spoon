#!/usr/bin/env python3
"""Fills a test server with people and conversations, to look at the window.

Prints nothing; the user to sign in as is "robin", password "password".
"""

import io
import json
import os
import struct
import urllib.parse
import urllib.request
import zlib

URL = os.environ["SPOON_TEST_SERVER"]
count = 0


def call(method, path, body=None, token=None, data=None, kind="application/json"):
    request = urllib.request.Request(URL + path, method=method)
    if token:
        request.add_header("Authorization", "Bearer " + token)
    request.add_header("Content-Type", kind)
    payload = data if data is not None else json.dumps(body or {}).encode()
    with urllib.request.urlopen(request, payload) as response:
        return json.loads(response.read())


def person(name, shown):
    token = call("POST", "/_matrix/client/v3/register",
                 {"username": name, "password": "password", "auth": {"type": "m.login.dummy"}})["access_token"]
    call("PUT", f"/_matrix/client/v3/profile/@{name}:localhost/displayname", {"displayname": shown}, token)
    return token


def send(token, room, content, kind="m.room.message"):
    global count
    count += 1
    room = urllib.parse.quote(room)
    return call("PUT", f"/_matrix/client/v3/rooms/{room}/send/{kind}/t{count}", content, token)["event_id"]


def say(token, room, text, html=None, reply=None):
    content = {"msgtype": "m.text", "body": text}
    if html:
        content |= {"format": "org.matrix.custom.html", "formatted_body": html}
    if reply:
        content["m.relates_to"] = {"m.in_reply_to": {"event_id": reply}}
    return send(token, room, content)


def picture(width, height, ground=(40, 70, 60)):
    """A hill at dusk, as a PNG."""
    rows = bytearray()
    for y in range(height):
        rows.append(0)
        for x in range(width):
            hill = height * (0.62 + 0.12 * (((x / width) * 2 - 1) ** 2) - 0.05 * ((x * 7 // width) % 2))
            t = y / height
            rows += bytes(ground) if y > hill else bytes((int(90 + 150 * t), int(110 + 60 * t), int(170 - 40 * t)))
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(bytes(rows))) + chunk(b"IEND", b""))


def room(owner, members, **options):
    made = call("POST", "/_matrix/client/v3/createRoom",
                {"preset": "private_chat", "invite": [f"@{n}:localhost" for n in members], **options}, owner)["room_id"]
    for name in members:
        call("POST", f"/_matrix/client/v3/join/{urllib.parse.quote(made)}", {}, tokens[name])
    return made


tokens = {n: person(n, s) for n, s in {
    "robin": "Robin", "elena": "Elena Ruiz", "sam": "Sam Okafor", "priya": "Priya Natarajan", "theo": "Theo Grant"}.items()}
robin, elena, sam, priya, theo = tokens.values()

# Sam has a picture, which is also how the chat with him should look.
face = call("POST", "/_matrix/media/v3/upload?filename=sam.png", token=sam, data=picture(96, 96), kind="image/png")["content_uri"]
call("PUT", "/_matrix/client/v3/profile/@sam:localhost/avatar_url", {"avatar_url": face}, sam)
crowd = [f"guest{i}" for i in range(1, 15)]
for i, name in enumerate(crowd):
    tokens[name] = person(name, ["Ada", "Bram", "Chidi", "Dora", "Emre", "Fleur", "Goro"][i % 7] + f" {i + 1}")
    # Most have a picture, in a color of their own.
    if i % 3:
        ground = (60 + 37 * i % 160, 40 + 61 * i % 160, 60 + 89 * i % 160)
        own = call("POST", "/_matrix/media/v3/upload?filename=me.png", token=tokens[name],
                   data=picture(48, 48, ground), kind="image/png")["content_uri"]
        call("PUT", f"/_matrix/client/v3/profile/@{name}:localhost/avatar_url", {"avatar_url": own}, tokens[name])

old = room(theo, ["robin"], name="Book Club", topic="Next: The Left Hand of Darkness")
say(theo, old, "Same time next week?")

drawer = room(elena, ["robin", "sam", "priya", *crowd], name="Cutlery Drawer", topic="Spoons, forks, and what to do about them")
uri = None
for i in range(int(os.environ.get("SPOON_DEMO_MESSAGES", 60))):
    who = [elena, sam, priya][i // 4 % 3]
    # Of all sizes, with pictures and answers to messages far above.
    text = f"Older message number {i + 1}" + " and then some more" * (i * 7 % 23 if i >= 60 else 0)
    said = say(who, drawer, text, reply=first if i % 11 == 10 else None)
    if i == 0:
        first = said
    if i % 17 == 16:
        if not uri:
            hill = picture(640, 400)
            uri = call("POST", "/_matrix/media/v3/upload?filename=ridge.png", token=elena, data=hill, kind="image/png")["content_uri"]
        send(who, drawer, {"msgtype": "m.image", "body": f"ridge-{i}.png", "url": uri,
                           "info": {"mimetype": "image/png", "w": 640, "h": 400, "size": len(hill)}})
say(elena, drawer, "Morning! The new drawer dividers are in.")
say(elena, drawer, "They *finally* fit", "They <em>finally</em> fit")
hill = picture(640, 400)
uri = call("POST", "/_matrix/media/v3/upload?filename=ridge.png", token=elena, data=hill, kind="image/png")["content_uri"]
send(elena, drawer, {"msgtype": "m.image", "body": "ridge.png", "url": uri,
                     "info": {"mimetype": "image/png", "w": 640, "h": 400, "size": len(hill)}})
first = say(sam, drawer, "Do we sort by size or by use?\n\n1. size\n2. use",
            "Do we sort by <strong>size</strong> or by <strong>use</strong>?<ol><li>size</li><li>use</li></ol>")
answer = say(robin, drawer, "By use. Soup spoons at the front.", reply=first)
send(sam, drawer, {"m.relates_to": {"rel_type": "m.annotation", "event_id": answer, "key": "🥄"}}, "m.reaction")
send(priya, drawer, {"m.relates_to": {"rel_type": "m.annotation", "event_id": answer, "key": "🥄"}}, "m.reaction")
say(priya, drawer, "Plan's here: https://example.org/drawer?v=2 and `sort --by use`",
    'Plan\'s here: <a href="https://example.org/drawer?v=2">https://example.org/drawer?v=2</a> and <code>sort --by use</code>')
send(priya, drawer, {"msgtype": "m.file", "body": "drawer-plan.pdf", "url": uri,
                     "info": {"mimetype": "application/pdf", "size": 482133}})
last = say(robin, drawer, "👍")


def has_read(token, room, event):
    call("POST", f"/_matrix/client/v3/rooms/{urllib.parse.quote(room)}/receipt/m.read/{urllib.parse.quote(event)}", {}, token)


# Not everyone has read everything.
has_read(sam, drawer, last)
has_read(priya, drawer, last)
for name in crowd[:6]:
    has_read(tokens[name], drawer, answer)
for name in crowd[6:8]:
    has_read(tokens[name], drawer, first)

# Left off long ago (SPOON_DEMO_UNREAD messages).
unread = int(os.environ.get("SPOON_DEMO_UNREAD", "30"))
swap = room(priya, ["robin", "theo"], name="Recipe Swap")
for i in range(20):
    read = say((priya, theo)[i % 2], swap, f"Recipe {i}: stir " + "and stir " * (i % 9))
has_read(robin, swap, read)
for i in range(20, 20 + unread):
    say((priya, theo)[i // 3 % 2], swap, f"Recipe {i}: stir " + "and stir " * (i * 7 % 40))

chat = room(sam, ["robin"], is_direct=True)
call("PUT", "/_matrix/client/v3/user/@robin:localhost/account_data/m.direct", {"@sam:localhost": [chat]}, robin)
say(sam, chat, "Can you bring the big ladle on Saturday?")
say(robin, chat, "Sure thing")
say(sam, chat, "You're the best. Also: Robin, don't forget the lid this time!")
has_read(sam, chat, say(robin, chat, "The lid lives with the ladle now"))
say(robin, chat, "And they are very happy together")
own = room(robin, ["theo"], name="Garden Shed")
say(theo, own, "Who has the key?")
call("POST", "/_matrix/client/v3/createRoom", {"name": "Pottery Night", "invite": ["@robin:localhost"]}, priya)
