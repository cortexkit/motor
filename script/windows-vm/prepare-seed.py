#!/usr/bin/env python3
"""Render the Windows job image setup answer template."""
import secrets
import xml.etree.ElementTree as ET

NAMESPACE = "urn:schemas-microsoft-com:unattend"
WCM = "http://schemas.microsoft.com/WMIConfig/2002/State"


def bootstrap_password():
    """A one-time setup password that is safe inside the template's XML comment.

    The unattended template also names the password placeholder in a comment,
    and XML forbids "--" inside a comment. token_urlsafe can emit "-", so a
    password with two in a row made the rendered answer unparseable about one
    time in eight. Its alphabet without "-" keeps 62 of 64 symbols.
    """
    return "Aa1!" + secrets.token_urlsafe(36).replace("-", "_")


def job_answer(answer, bootstrap_command):
    """Register elevated bootstrap during Setup, not from the interactive account."""
    tag = lambda name: f"{{{NAMESPACE}}}{name}"
    tree = ET.fromstring(answer)
    specialize = tree.find(f"{tag('settings')}[@pass='specialize']")
    component = ET.SubElement(specialize, tag("component"), {
        "name": "Microsoft-Windows-Deployment", "processorArchitecture": "amd64",
        "publicKeyToken": "31bf3856ad364e35", "language": "neutral", "versionScope": "nonSxS",
    })
    synchronous = ET.SubElement(component, tag("RunSynchronous"))
    command = ET.SubElement(synchronous, tag("RunSynchronousCommand"), {f"{{{WCM}}}action": "add"})
    ET.SubElement(command, tag("Order")).text = "1"
    ET.SubElement(command, tag("Description")).text = "Register SYSTEM job-image bootstrap"
    ET.SubElement(command, tag("Path")).text = bootstrap_command
    ET.register_namespace("", NAMESPACE)
    ET.register_namespace("wcm", WCM)
    return ET.tostring(tree, encoding="unicode")
