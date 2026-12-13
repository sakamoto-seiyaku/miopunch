use std::ops::Range;

/// Locate the latter half of the SNI hostname in the first TLS ClientHello.
///
/// QUIC CRYPTO frames carry raw handshake messages, without TLS record headers.
/// The sending order follows quic-go #5107.
pub(super) fn sni_tail(data: &[u8]) -> Option<Range<usize>> {
    let [1, high, middle, low, body @ ..] = data else {
        return None;
    };
    let hello_len = u32::from_be_bytes([0, *high, *middle, *low]) as usize;
    let mut hello = body.get(..hello_len)?.get(34..)?; // version and random
    take_vector::<1>(&mut hello)?; // session ID
    take_vector::<2>(&mut hello)?; // cipher suites
    take_vector::<1>(&mut hello)?; // compression methods
    let mut extensions = take_vector::<2>(&mut hello)?;
    let extensions_end = 4 + hello_len - hello.len();
    while !extensions.is_empty() {
        let (kind, next) = extensions.split_at_checked(2)?;
        extensions = next;
        let extension = take_vector::<2>(&mut extensions)?;
        if kind != [0, 0] {
            continue;
        }

        let mut extension = extension;
        let mut names = take_vector::<2>(&mut extension)?;
        let names_end = extensions_end - extensions.len() - extension.len();
        while let Some((&name_type, rest)) = names.split_first() {
            names = rest;
            let name = take_vector::<2>(&mut names)?;
            if name_type == 0 && name.len() >= 2 {
                let end = names_end - names.len();
                return Some(end - name.len().div_ceil(2)..end);
            }
        }
        return None;
    }
    None
}

fn take_vector<'a, const WIDTH: usize>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, rest) = input.split_at_checked(WIDTH)?;
    let length = length
        .iter()
        .fold(0usize, |length, &byte| (length << 8) | usize::from(byte));
    let (value, remaining) = rest.split_at_checked(length)?;
    *input = remaining;
    Some(value)
}

#[cfg(all(test, feature = "ring"))]
mod tests {
    use std::{collections::VecDeque, sync::Arc};

    use bytes::Bytes;
    use rustls::{RootCertStore, crypto::ring, quic};

    use crate::{TokenMemoryCache, connection::ConnectionSide};

    #[test]
    fn rustls_client_hello_is_reassembled_from_original_offsets() {
        let host = "qad.example.test";
        let mut provider = ring::default_provider();
        provider.kx_groups = vec![ring::kx_group::X25519];
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        let mut tls = quic::ClientConnection::new(
            Arc::new(config),
            quic::Version::V1,
            host.try_into().unwrap(),
            vec![],
        )
        .unwrap();
        let mut hello = Vec::new();
        tls.write_hs(&mut hello);
        let hello = Bytes::from(hello);
        // Rustls's supported_groups vector contains one group, X25519 (29).
        assert!(
            hello
                .windows(8)
                .any(|bytes| bytes == [0, 10, 0, 4, 0, 2, 0, 29])
        );

        // Rustls randomizes extension order. Exercise SNI both before other
        // extensions and last, where there is no suffix fragment to emit.
        let mut remainder = &hello[4 + 34..];
        super::take_vector::<1>(&mut remainder).unwrap(); // session ID
        super::take_vector::<2>(&mut remainder).unwrap(); // cipher suites
        super::take_vector::<1>(&mut remainder).unwrap(); // compression methods
        let extensions = super::take_vector::<2>(&mut remainder).unwrap();
        assert!(remainder.is_empty());
        let extensions_start = hello.len() - extensions.len();
        let mut position = 0;
        let mut sni_range = None;
        while position < extensions.len() {
            let len =
                u16::from_be_bytes([extensions[position + 2], extensions[position + 3]]) as usize;
            let end = position + 4 + len;
            if extensions[position..position + 2] == [0, 0] {
                sni_range = Some(position..end);
            }
            position = end;
        }
        let sni_range = sni_range.unwrap();
        let sni = &extensions[sni_range.clone()];
        // Extension type and length, server-name-list length, name type and length.
        assert_eq!(&sni[9..], host.as_bytes());
        let side = |enabled| ConnectionSide::Client {
            token: Bytes::new(),
            token_store: Arc::new(TokenMemoryCache::default()),
            server_name: host.into(),
            initial_sni_fragmentation: enabled,
        };

        for sni_first in [true, false] {
            let mut reordered = hello[..extensions_start].to_vec();
            if sni_first {
                reordered.extend_from_slice(sni);
            }
            reordered.extend_from_slice(&extensions[..sni_range.start]);
            reordered.extend_from_slice(&extensions[sni_range.end..]);
            if !sni_first {
                reordered.extend_from_slice(sni);
            }
            let hello = Bytes::from(reordered);
            let host_start = if sni_first {
                extensions_start + 9
            } else {
                hello.len() - sni.len() + 9
            };
            let tail_start = host_start + host.len() / 2;
            let tail_end = host_start + host.len();
            let mut pending = VecDeque::new();
            side(false).queue_client_hello(&mut pending, hello.clone());
            assert_eq!(pending.len(), 1);
            let whole = pending.pop_front().unwrap();
            assert_eq!(whole.offset, 0);
            assert_eq!(whole.data, hello);

            side(true).queue_client_hello(&mut pending, hello.clone());
            let mut ranges = vec![0..tail_start];
            if tail_end < hello.len() {
                ranges.push(tail_end..hello.len());
            }
            ranges.push(tail_start..tail_end);
            assert_eq!(pending.len(), if sni_first { 3 } else { 2 });
            assert_eq!(pending.len(), ranges.len());
            assert_eq!(
                &pending.back().unwrap().data[..],
                &host.as_bytes()[host.len() / 2..]
            );
            let mut reconstructed = vec![0; hello.len()];
            for (fragment, range) in pending.into_iter().zip(ranges) {
                assert_eq!(fragment.offset, range.start as u64);
                assert_eq!(&fragment.data[..], &hello[range.clone()]);
                reconstructed[range].copy_from_slice(&fragment.data);
            }
            assert_eq!(reconstructed, hello);
        }
    }
}
