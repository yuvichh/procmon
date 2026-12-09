//! Sample TCP transfer counters on established IPv4 and IPv6 connections.
use super::{HashMap, NetworkTotals, Pid};
use std::ptr::{from_mut, from_ref, null_mut};
use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows_sys::Win32::NetworkManagement::IpHelper::*;
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, IN6_ADDR, IN6_ADDR_0};

fn table(family: u16) -> Option<Vec<u32>> {
    let mut data = vec![0u32; 1024];
    loop {
        let mut size = size_of_val(data.as_slice()) as u32;
        let status = unsafe {
            GetExtendedTcpTable(
                data.as_mut_ptr().cast(),
                &mut size,
                0,
                family.into(),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if status == 0 {
            return Some(data);
        }
        if status != ERROR_INSUFFICIENT_BUFFER || size as usize <= size_of_val(data.as_slice()) {
            return None;
        }
        data.resize((size as usize).div_ceil(4), 0);
    }
}

enum Row {
    V4(MIB_TCPROW_LH),
    V6(MIB_TCP6ROW),
}

impl Row {
    fn totals(&self, admin: bool) -> Option<NetworkTotals> {
        let mut enabled = TCP_ESTATS_DATA_RW_v0::default();
        let mut data = TCP_ESTATS_DATA_ROD_v0::default();
        let rw = from_mut(&mut enabled).cast();
        let rod = from_mut(&mut data).cast();
        let kind = TcpConnectionEstatsData;
        let len = size_of_val(&data) as u32;
        let status = unsafe {
            match self {
                Self::V4(r) => {
                    GetPerTcpConnectionEStats(r, kind, rw, 0, 1, null_mut(), 0, 0, rod, 0, len)
                }
                Self::V6(r) => {
                    GetPerTcp6ConnectionEStats(r, kind, rw, 0, 1, null_mut(), 0, 0, rod, 0, len)
                }
            }
        };
        if status != 0 || !enabled.EnableCollection {
            if admin {
                let on = TCP_ESTATS_DATA_RW_v0 {
                    EnableCollection: true,
                };
                unsafe {
                    match self {
                        Self::V4(r) => {
                            SetPerTcpConnectionEStats(r, kind, from_ref(&on).cast(), 0, 1, 0)
                        }
                        Self::V6(r) => {
                            SetPerTcp6ConnectionEStats(r, kind, from_ref(&on).cast(), 0, 1, 0)
                        }
                    }
                };
            }
            return None;
        }
        Some(NetworkTotals {
            bytes_in: data.DataBytesIn,
            bytes_out: data.DataBytesOut,
            packets_in: data.SegsIn,
            packets_out: data.SegsOut,
        })
    }
}

pub(super) fn read_totals() -> Option<HashMap<(Pid, String), NetworkTotals>> {
    let admin = crate::recovery::is_elevated();
    let mut totals = HashMap::new();
    for family in [AF_INET, AF_INET6] {
        let Some(data) = table(family) else { continue };
        let stride = if family == AF_INET {
            size_of::<MIB_TCPROW_OWNER_PID>()
        } else {
            size_of::<MIB_TCP6ROW_OWNER_PID>()
        } / 4;
        for entry in data[1..].chunks_exact(stride).take(data[0] as usize) {
            let (row, pid, id) = if family == AF_INET {
                let r = unsafe {
                    entry
                        .as_ptr()
                        .cast::<MIB_TCPROW_OWNER_PID>()
                        .read_unaligned()
                };
                if r.dwState != MIB_TCP_STATE_ESTAB as u32 {
                    continue;
                }
                let row = MIB_TCPROW_LH {
                    Anonymous: MIB_TCPROW_LH_0 { dwState: r.dwState },
                    dwLocalAddr: r.dwLocalAddr,
                    dwLocalPort: r.dwLocalPort,
                    dwRemoteAddr: r.dwRemoteAddr,
                    dwRemotePort: r.dwRemotePort,
                };
                (
                    Row::V4(row),
                    r.dwOwningPid,
                    format!(
                        "{}:{}-{}:{}",
                        r.dwLocalAddr, r.dwLocalPort, r.dwRemoteAddr, r.dwRemotePort
                    ),
                )
            } else {
                let r = unsafe {
                    entry
                        .as_ptr()
                        .cast::<MIB_TCP6ROW_OWNER_PID>()
                        .read_unaligned()
                };
                if r.dwState != MIB_TCP_STATE_ESTAB as u32 {
                    continue;
                }
                let addr = |bytes| IN6_ADDR {
                    u: IN6_ADDR_0 { Byte: bytes },
                };
                let row = MIB_TCP6ROW {
                    State: r.dwState as i32,
                    LocalAddr: addr(r.ucLocalAddr),
                    RemoteAddr: addr(r.ucRemoteAddr),
                    dwLocalScopeId: r.dwLocalScopeId,
                    dwRemoteScopeId: r.dwRemoteScopeId,
                    dwLocalPort: r.dwLocalPort,
                    dwRemotePort: r.dwRemotePort,
                };
                (
                    Row::V6(row),
                    r.dwOwningPid,
                    format!(
                        "{:?}%{}:{}-{:?}%{}:{}",
                        r.ucLocalAddr,
                        r.dwLocalScopeId,
                        r.dwLocalPort,
                        r.ucRemoteAddr,
                        r.dwRemoteScopeId,
                        r.dwRemotePort
                    ),
                )
            };
            if let Some(stats) = row.totals(admin) {
                totals.insert((Pid(pid), id), stats);
            }
        }
    }
    Some(totals)
}
