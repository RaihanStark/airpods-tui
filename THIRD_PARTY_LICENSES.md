# Third-Party Licenses & Credits

This project is a derivative fork of [`annoyedmilk/airpods-tui`](https://github.com/annoyedmilk/airpods-tui), licensed under **GPL-3.0-or-later** (see [LICENSE](LICENSE)).

## `superninjv/airpods-helper` (MIT License)

The AAC-ELD microphone streaming implementation in `src/mic/` (`protocol.rs`, `fdk.rs`, `source.rs`, `mod.rs`) is ported from [`superninjv/airpods-helper`](https://github.com/superninjv/airpods-helper):

```text
MIT License

Copyright (c) 2026 Jack Hernandez

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## `librepods-org/librepods` (GPL-3.0)

The AACP opcode `0x58` AAC-ELD microphone protocol constants and 64 kHz playout rate were originally reverse-engineered in [LibrePods PR #655](https://github.com/librepods-org/librepods/pull/655) (`librepods-org/librepods`).
