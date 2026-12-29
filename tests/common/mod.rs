#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

const MOUNT_PROG: u32 = 100005;
const MOUNT_VERS: u32 = 3;
const MOUNTPROC3_MNT: u32 = 1;
const MOUNTPROC3_UMNT: u32 = 3;

const NFS_PROG: u32 = 100003;
const NFS_VERS: u32 = 3;
const NFSPROC3_GETATTR: u32 = 1;
const NFSPROC3_SETATTR: u32 = 2;
const NFSPROC3_LOOKUP: u32 = 3;
const NFSPROC3_READLINK: u32 = 5;
const NFSPROC3_READ: u32 = 6;
const NFSPROC3_WRITE: u32 = 7;
const NFSPROC3_REMOVE: u32 = 12;
const NFSPROC3_READDIR: u32 = 16;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct NfsAttr {
    pub ftype: u32,
    pub mode: u32,
    pub size: u64,
    pub fileid: u64,
    pub mtime_sec: u32,
    pub mtime_nsec: u32,
}

impl NfsAttr {
    pub fn mtime_ns(&self) -> u128 {
        (self.mtime_sec as u128) * 1_000_000_000 + (self.mtime_nsec as u128)
    }
}

struct XdrBuf(Vec<u8>);

impl XdrBuf {
    fn new() -> Self {
        Self(Vec::new())
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn opaque(&mut self, data: &[u8]) {
        self.u32(data.len() as u32);
        self.0.extend_from_slice(data);
        let pad = (4 - (data.len() % 4)) % 4;
        for _ in 0..pad {
            self.0.push(0);
        }
    }
    fn str(&mut self, s: &str) {
        self.opaque(s.as_bytes());
    }
}

struct XdrReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> XdrReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn u32(&mut self) -> u32 {
        let v = u32::from_be_bytes(self.buf[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        v
    }
    fn u64(&mut self) -> u64 {
        let v = u64::from_be_bytes(self.buf[self.pos..self.pos + 8].try_into().unwrap());
        self.pos += 8;
        v
    }
    fn skip(&mut self, n: usize) {
        self.pos += n;
    }
    fn opaque(&mut self) -> Vec<u8> {
        let len = self.u32() as usize;
        let out = self.buf[self.pos..self.pos + len].to_vec();
        let pad = (4 - (len % 4)) % 4;
        self.pos += len + pad;
        out
    }
    fn read_fattr3(&mut self) -> NfsAttr {
        let ftype = self.u32();
        let mode = self.u32();
        let _nlink = self.u32();
        let _uid = self.u32();
        let _gid = self.u32();
        let size = self.u64();
        let _used = self.u64();
        let _rdev1 = self.u32();
        let _rdev2 = self.u32();
        let _fsid = self.u64();
        let fileid = self.u64();
        let _atime_sec = self.u32();
        let _atime_nsec = self.u32();
        let mtime_sec = self.u32();
        let mtime_nsec = self.u32();
        let _ctime_sec = self.u32();
        let _ctime_nsec = self.u32();
        NfsAttr {
            ftype,
            mode,
            size,
            fileid,
            mtime_sec,
            mtime_nsec,
        }
    }
    fn skip_post_op_attr(&mut self) {
        if self.u32() != 0 {
            self.skip(84);
        }
    }
}

pub struct NfsClient {
    stream: TcpStream,
    xid: u32,
}

impl NfsClient {
    pub fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect NFSv3 TCP");
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        Self { stream, xid: 1 }
    }

    fn call(&mut self, prog: u32, vers: u32, proc_num: u32, args: &[u8]) -> Vec<u8> {
        let xid = self.xid;
        self.xid += 1;

        let mut req = XdrBuf::new();
        req.u32(xid);
        req.u32(0); // CALL
        req.u32(2); // RPCv2
        req.u32(prog);
        req.u32(vers);
        req.u32(proc_num);
        // AUTH_NONE cred + verf
        req.u32(0);
        req.u32(0);
        req.u32(0);
        req.u32(0);
        req.0.extend_from_slice(args);

        let rm = 0x8000_0000u32 | (req.0.len() as u32);
        self.stream.write_all(&rm.to_be_bytes()).unwrap();
        self.stream.write_all(&req.0).unwrap();
        self.stream.flush().unwrap();

        let mut resp = Vec::new();
        loop {
            let mut hdr = [0u8; 4];
            self.stream.read_exact(&mut hdr).unwrap();
            let val = u32::from_be_bytes(hdr);
            let last = (val & 0x8000_0000) != 0;
            let len = (val & 0x7FFF_FFFF) as usize;
            let start = resp.len();
            resp.resize(start + len, 0);
            self.stream.read_exact(&mut resp[start..]).unwrap();
            if last {
                break;
            }
        }

        let mut r = XdrReader::new(&resp);
        assert_eq!(r.u32(), xid, "XID mismatch");
        assert_eq!(r.u32(), 1, "expected REPLY");
        assert_eq!(r.u32(), 0, "expected MSG_ACCEPTED");
        let _verf_flavor = r.u32();
        let _verf_body = r.opaque();
        assert_eq!(r.u32(), 0, "expected ACCEPT_STAT SUCCESS");
        resp[r.pos..].to_vec()
    }

    pub fn mount(&mut self, path: &str) -> Vec<u8> {
        let mut a = XdrBuf::new();
        a.str(path);
        let body = self.call(MOUNT_PROG, MOUNT_VERS, MOUNTPROC3_MNT, &a.0);
        let mut r = XdrReader::new(&body);
        assert_eq!(r.u32(), 0, "MOUNTPROC3_MNT failed");
        r.opaque()
    }

    pub fn umount(&mut self, path: &str) {
        let mut a = XdrBuf::new();
        a.str(path);
        let _ = self.call(MOUNT_PROG, MOUNT_VERS, MOUNTPROC3_UMNT, &a.0);
    }

    pub fn getattr(&mut self, fh: &[u8]) -> NfsAttr {
        let mut a = XdrBuf::new();
        a.opaque(fh);
        let body = self.call(NFS_PROG, NFS_VERS, NFSPROC3_GETATTR, &a.0);
        let mut r = XdrReader::new(&body);
        assert_eq!(r.u32(), 0, "GETATTR failed");
        r.read_fattr3()
    }

    pub fn lookup(&mut self, dir_fh: &[u8], name: &str) -> Result<Vec<u8>, u32> {
        let mut a = XdrBuf::new();
        a.opaque(dir_fh);
        a.str(name);
        let body = self.call(NFS_PROG, NFS_VERS, NFSPROC3_LOOKUP, &a.0);
        let mut r = XdrReader::new(&body);
        let status = r.u32();
        if status != 0 {
            return Err(status);
        }
        Ok(r.opaque())
    }

    pub fn readlink(&mut self, fh: &[u8]) -> String {
        let mut a = XdrBuf::new();
        a.opaque(fh);
        let body = self.call(NFS_PROG, NFS_VERS, NFSPROC3_READLINK, &a.0);
        let mut r = XdrReader::new(&body);
        assert_eq!(r.u32(), 0, "READLINK failed");
        r.skip_post_op_attr();
        String::from_utf8(r.opaque()).unwrap()
    }

    /// Walks a slash-separated path from `root_fh`, automatically resolving symlinks.
    pub fn resolve_path(&mut self, root_fh: &[u8], path: &str) -> Vec<u8> {
        let mut cur = root_fh.to_vec();
        let mut parts: Vec<String> = path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        let mut idx = 0;
        let mut hops = 0;
        while idx < parts.len() {
            let seg = &parts[idx];
            let next = self
                .lookup(&cur, seg)
                .unwrap_or_else(|e| panic!("LOOKUP failed for '{seg}' in '{path}': nfsstat={e}"));
            let attr = self.getattr(&next);
            if attr.ftype == 5 {
                // NF3LNK
                hops += 1;
                assert!(hops < 16, "symlink loop");
                let target = self.readlink(&next);
                let mut rest: Vec<String> = target
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .collect();
                rest.extend_from_slice(&parts[idx + 1..]);
                parts = rest;
                idx = 0;
                // Relative to parent dir `cur`
            } else {
                cur = next;
                idx += 1;
            }
        }
        cur
    }

    pub fn readdir(&mut self, dir_fh: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        let mut cookie = 0u64;
        loop {
            let mut a = XdrBuf::new();
            a.opaque(dir_fh);
            a.u64(cookie);
            a.u64(0); // cookieverf
            a.u32(65536);
            let body = self.call(NFS_PROG, NFS_VERS, NFSPROC3_READDIR, &a.0);
            let mut r = XdrReader::new(&body);
            assert_eq!(r.u32(), 0, "READDIR failed");
            r.skip_post_op_attr();
            let _verf = r.u64();
            while r.u32() != 0 {
                let _fileid = r.u64();
                let name = String::from_utf8(r.opaque()).unwrap();
                cookie = r.u64();
                out.push(name);
            }
            let eof = r.u32();
            if eof != 0 {
                break;
            }
        }
        out
    }

    /// Mimics macOS `noac` POSIX `open` + `read`: calls `GETATTR` first (getting exact size & mtime),
    /// then reads in 128KB chunks until EOF and verifies byte count matches `GETATTR.size`!
    pub fn read_file_with_attr(&mut self, fh: &[u8]) -> (Vec<u8>, NfsAttr) {
        let attr = self.getattr(fh);
        let mut out = Vec::with_capacity(attr.size as usize);
        let mut offset = 0u64;
        loop {
            let mut a = XdrBuf::new();
            a.opaque(fh);
            a.u64(offset);
            a.u32(131072);
            let body = self.call(NFS_PROG, NFS_VERS, NFSPROC3_READ, &a.0);
            let mut r = XdrReader::new(&body);
            assert_eq!(r.u32(), 0, "READ failed");
            r.skip_post_op_attr();
            let _count = r.u32();
            let eof = r.u32();
            let chunk = r.opaque();
            offset += chunk.len() as u64;
            out.extend_from_slice(&chunk);
            if eof != 0 || chunk.is_empty() {
                break;
            }
        }
        assert_eq!(
            out.len() as u64,
            attr.size,
            "GETATTR size ({}) != READ bytes ({})",
            attr.size,
            out.len()
        );
        (out, attr)
    }

    /// Reads an append-only live file (`console.log`, `network/summary.tsv`) where new bytes may
    /// arrive between `GETATTR` and `READ`.
    pub fn read_live_file(&mut self, fh: &[u8]) -> (Vec<u8>, NfsAttr) {
        let attr = self.getattr(fh);
        let mut out = Vec::with_capacity(attr.size as usize);
        let mut offset = 0u64;
        loop {
            let mut a = XdrBuf::new();
            a.opaque(fh);
            a.u64(offset);
            a.u32(131072);
            let body = self.call(NFS_PROG, NFS_VERS, NFSPROC3_READ, &a.0);
            let mut r = XdrReader::new(&body);
            assert_eq!(r.u32(), 0, "READ failed");
            r.skip_post_op_attr();
            let _count = r.u32();
            let eof = r.u32();
            let chunk = r.opaque();
            offset += chunk.len() as u64;
            out.extend_from_slice(&chunk);
            if eof != 0 || chunk.is_empty() {
                break;
            }
        }
        (out, attr)
    }

    /// Mimics shell `echo ... > file`: sends `SETATTR(size=0)` then `WRITE(offset=0, data)`.
    pub fn truncate_and_write(&mut self, fh: &[u8], data: &[u8]) {
        // SETATTR(size=0)
        let mut sa = XdrBuf::new();
        sa.opaque(fh);
        sa.u32(0); // set_mode=false
        sa.u32(0); // set_uid=false
        sa.u32(0); // set_gid=false
        sa.u32(1); // set_size=true
        sa.u64(0); // size=0
        sa.u32(0); // atime=DONT_CHANGE
        sa.u32(0); // mtime=DONT_CHANGE
        sa.u32(0); // guard=false
        let body = self.call(NFS_PROG, NFS_VERS, NFSPROC3_SETATTR, &sa.0);
        let mut r = XdrReader::new(&body);
        assert_eq!(r.u32(), 0, "SETATTR(size=0) failed");

        // WRITE
        let mut wa = XdrBuf::new();
        wa.opaque(fh);
        wa.u64(0); // offset
        wa.u32(data.len() as u32);
        wa.u32(2); // FILE_SYNC
        wa.opaque(data);
        let wbody = self.call(NFS_PROG, NFS_VERS, NFSPROC3_WRITE, &wa.0);
        let mut wr = XdrReader::new(&wbody);
        assert_eq!(wr.u32(), 0, "WRITE failed");
    }

    pub fn remove(&mut self, dir_fh: &[u8], name: &str) {
        let mut a = XdrBuf::new();
        a.opaque(dir_fh);
        a.str(name);
        let body = self.call(NFS_PROG, NFS_VERS, NFSPROC3_REMOVE, &a.0);
        let mut r = XdrReader::new(&body);
        assert_eq!(r.u32(), 0, "REMOVE failed for {name}");
    }
}
