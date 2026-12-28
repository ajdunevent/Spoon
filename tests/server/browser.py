#!/usr/bin/env python3
"""Stands in for a person signing in: browser.py URL USER PASSWORD

Opens the page, fills in every form on the way, and follows it back to Spoon.
"""

import html
import re
import sys
import urllib.parse
import urllib.request
from http.cookiejar import CookieJar

url, user, password = sys.argv[1:]
opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(CookieJar()))
page = opener.open(url)
for _ in range(6):
    here = page.geturl()
    text = page.read().decode()
    if "code=" in here:
        print("back at", urllib.parse.urlsplit(here).netloc)
        sys.exit(0)
    forms = re.findall(r"<form\b[^>]*>.*?</form>", text, re.S)
    if not forms:
        sys.exit(f"no form on {here}:\n{text[:2000]}")
    form = forms[0]
    fields = {}
    for tag in re.findall(r"<input\b[^>]*>", form):
        attrs = dict(re.findall(r'(\w+)="([^"]*)"', tag))
        if "name" in attrs:
            fields[attrs["name"]] = html.unescape(attrs.get("value", ""))
    for tag in re.findall(r"<button\b[^>]*>", form)[:1]:
        attrs = dict(re.findall(r'(\w+)="([^"]*)"', tag))
        if "name" in attrs:
            fields[attrs["name"]] = attrs.get("value", "")
    if "username" in fields:
        fields["username"] = user
    if "password" in fields:
        fields["password"] = password
    action = re.search(r'action="([^"]*)"', form.split(">")[0])
    target = urllib.parse.urljoin(here, html.unescape(action[1])) if action else here
    page = opener.open(target, urllib.parse.urlencode(fields).encode())
sys.exit("lost on the way")
