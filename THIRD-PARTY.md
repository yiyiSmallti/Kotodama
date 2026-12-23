# Third-party work

## Libraries.dev and friends.dev

What the client draws on the screen follows four packages by Jakub Antalik
(<https://libraries.dev>). They are written for browsers; `crates/kotodama-overlay` redraws them
natively, with their numbers:

| Package | Version | Where |
|---|---|---|
| `border-beam` | 1.4.1 | `src/border.rs`: the light round the screen |
| `voice-glow` | 0.5.0 | `src/glow.rs`: the light of a voice in the island |
| `thinking-orbs` | 0.3.2 | `src/orb.rs`: the globe of dots in the island |
| `friends.dev` | 0.2.18 | `src/paint.rs`: the outline of the pointer |

All four are under this licence:

> MIT License
>
> Copyright (c) 2026 Jakub Antalik
>
> Permission is hereby granted, free of charge, to any person obtaining a copy
> of this software and associated documentation files (the "Software"), to deal
> in the Software without restriction, including without limitation the rights
> to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
> copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in all
> copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
> IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
> FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
> AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
> LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
> OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
> SOFTWARE.

## TLS

The programs encrypt `wss://` connections with [rustls](https://github.com/rustls/rustls) and
[AWS-LC](https://github.com/aws/aws-lc), which are compiled into them. AWS-LC comes from BoringSSL
and OpenSSL. The licences and copyright notices of these libraries, and of those that they need, are
in [`licenses/tls.txt`](licenses/tls.txt).
