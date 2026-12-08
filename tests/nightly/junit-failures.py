#!/usr/bin/env python3
"""Print one line per failed test case in each JUnit file given:
<suite name><TAB><test case name>.

A file that cannot be read, or that holds no test case at all, prints a
line too ("(unreadable)", "(no test cases)"): a run that never reported is
a failure, never an empty, passing list.
"""
import sys
import xml.etree.ElementTree as ET

for path in sys.argv[1:]:
    try:
        root = ET.parse(path).getroot()
    except (OSError, ET.ParseError) as e:
        print(f"{path}\t(unreadable): {e}")
        continue
    cases = 0
    for suite in root.iter("testsuite"):
        for case in suite.iter("testcase"):
            cases += 1
            if case.find("failure") is not None or case.find("error") is not None:
                print(f"{suite.get('name', '')}\t{case.get('name', '')}")
    if cases == 0:
        print(f"{path}\t(no test cases)")
