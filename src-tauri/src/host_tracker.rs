use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db;
use crate::scanner::{ScanResult, ServiceInfo};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredHost {
    pub id: String,
    pub ip: String,
    pub hostname: Option<String>,
    pub mac_address: Option<String>,
    pub device_type: String,
    pub vendor: Option<String>,
    pub first_seen: i64,
    pub last_seen: i64,
    pub scan_count: i32,
    pub services: Vec<ServiceInfo>,
}

#[derive(Clone)]
pub struct HostTracker {
    db_path: String,
}

impl HostTracker {
    pub fn new(db_path: String) -> Self {
        Self { db_path }
    }

    fn open_connection(&self) -> Result<Connection, String> {
        db::open_connection(&self.db_path)
    }

    pub fn save_host(&self, scan_result: &ScanResult) -> Result<String, String> {
        let mut conn = self.open_connection()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Failed to begin transaction: {}", e))?;

        // Check if host already exists
        let existing: Result<(String, i64, i32), rusqlite::Error> = tx.query_row(
            "SELECT id, first_seen, scan_count FROM discovered_hosts WHERE ip = ?1",
            [&scan_result.ip],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        );

        let host_id = match existing {
            Ok((id, _first_seen, scan_count)) => {
                // Update existing host
                tx.execute(
                    "UPDATE discovered_hosts SET
                        hostname = ?1,
                        mac_address = ?2,
                        device_type = ?3,
                        vendor = ?4,
                        last_seen = ?5,
                        scan_count = ?6
                    WHERE id = ?7",
                    rusqlite::params![
                        scan_result.hostname,
                        scan_result.mac_address,
                        scan_result.device_type,
                        scan_result.vendor,
                        scan_result.last_seen,
                        scan_count + 1,
                        id,
                    ],
                )
                .map_err(|e| format!("Failed to update host: {}", e))?;
                id
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                // Insert new host
                let id = Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO discovered_hosts (id, ip, hostname, mac_address, device_type, vendor, first_seen, last_seen, scan_count)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    rusqlite::params![
                        id,
                        scan_result.ip,
                        scan_result.hostname,
                        scan_result.mac_address,
                        scan_result.device_type,
                        scan_result.vendor,
                        scan_result.last_seen,
                        scan_result.last_seen,
                        1,
                    ],
                ).map_err(|e| format!("Failed to insert host: {}", e))?;
                id
            }
            Err(e) => return Err(format!("Failed to query host: {}", e)),
        };

        // Update services
        for service in &scan_result.services {
            self.save_service(&tx, &host_id, service, scan_result.last_seen)?;
        }

        tx.commit()
            .map_err(|e| format!("Failed to commit host save: {}", e))?;

        Ok(host_id)
    }

    fn save_service(
        &self,
        conn: &Connection,
        host_id: &str,
        service: &ServiceInfo,
        timestamp: i64,
    ) -> Result<(), String> {
        // Check if service already exists
        let existing: Result<(String, i64), rusqlite::Error> = conn.query_row(
            "SELECT id, first_detected FROM host_services WHERE host_id = ?1 AND port = ?2 AND protocol = ?3",
            rusqlite::params![host_id, service.port, service.protocol],
            |row| Ok((row.get(0)?, row.get(1)?)),
        );

        match existing {
            Ok((id, _first_detected)) => {
                // Update existing service
                conn.execute(
                    "UPDATE host_services SET service = ?1, version = ?2, last_detected = ?3 WHERE id = ?4",
                    rusqlite::params![service.service, service.version, timestamp, id],
                ).map_err(|e| format!("Failed to update service: {}", e))?;
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                // Insert new service
                let id = Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT INTO host_services (id, host_id, port, protocol, service, version, first_detected, last_detected)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    rusqlite::params![
                        id,
                        host_id,
                        service.port,
                        service.protocol,
                        service.service,
                        service.version,
                        timestamp,
                        timestamp,
                    ],
                ).map_err(|e| format!("Failed to insert service: {}", e))?;
            }
            Err(e) => return Err(format!("Failed to query service: {}", e)),
        }

        Ok(())
    }

    #[cfg(test)]
    pub fn get_host(&self, ip: &str) -> Result<Option<DiscoveredHost>, String> {
        let conn = self.open_connection()?;

        let host_result: Result<DiscoveredHost, rusqlite::Error> = conn.query_row(
            "SELECT id, ip, hostname, mac_address, device_type, vendor, first_seen, last_seen, scan_count
             FROM discovered_hosts WHERE ip = ?1",
            [ip],
            |row| {
                Ok(DiscoveredHost {
                    id: row.get(0)?,
                    ip: row.get(1)?,
                    hostname: row.get(2)?,
                    mac_address: row.get(3)?,
                    device_type: row.get(4)?,
                    vendor: row.get(5)?,
                    first_seen: row.get(6)?,
                    last_seen: row.get(7)?,
                    scan_count: row.get(8)?,
                    services: Vec::new(), // Will be populated below
                })
            },
        );

        match host_result {
            Ok(mut host) => {
                // Load services for this host
                host.services = self.get_host_services(&conn, &host.id)?;
                Ok(Some(host))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(format!("Failed to get host: {}", e)),
        }
    }

    fn get_host_services(
        &self,
        conn: &Connection,
        host_id: &str,
    ) -> Result<Vec<ServiceInfo>, String> {
        let mut stmt = conn
            .prepare(
                "SELECT port, protocol, service, version FROM host_services WHERE host_id = ?1",
            )
            .map_err(|e| format!("Failed to prepare statement: {}", e))?;

        let services = stmt
            .query_map([host_id], |row| {
                Ok(ServiceInfo {
                    port: row.get(0)?,
                    protocol: row.get(1)?,
                    service: row.get(2)?,
                    version: row.get(3)?,
                })
            })
            .map_err(|e| format!("Failed to query services: {}", e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to collect services: {}", e))?;

        Ok(services)
    }

    pub fn list_hosts(&self, limit: Option<usize>) -> Result<Vec<DiscoveredHost>, String> {
        let conn = self.open_connection()?;

        // Use parameterized LIMIT binding (defense-in-depth per OWASP SQL Injection Prevention)
        // SQLite treats -1 as "no limit" when used with LIMIT, so we always bind a parameter.
        let effective_limit: i64 = limit.map(|l| l as i64).unwrap_or(-1);

        let mut stmt = conn.prepare(
            "SELECT id, ip, hostname, mac_address, device_type, vendor, first_seen, last_seen, scan_count
             FROM discovered_hosts ORDER BY last_seen DESC LIMIT ?1"
        ).map_err(|e| format!("Failed to prepare statement: {}", e))?;

        let hosts = stmt
            .query_map(rusqlite::params![effective_limit], |row| {
                Ok(DiscoveredHost {
                    id: row.get(0)?,
                    ip: row.get(1)?,
                    hostname: row.get(2)?,
                    mac_address: row.get(3)?,
                    device_type: row.get(4)?,
                    vendor: row.get(5)?,
                    first_seen: row.get(6)?,
                    last_seen: row.get(7)?,
                    scan_count: row.get(8)?,
                    services: Vec::new(),
                })
            })
            .map_err(|e| format!("Failed to query hosts: {}", e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to collect hosts: {}", e))?;

        // Load services for each host
        let mut hosts_with_services = Vec::new();
        for mut host in hosts {
            host.services = self.get_host_services(&conn, &host.id)?;
            hosts_with_services.push(host);
        }

        Ok(hosts_with_services)
    }


    pub fn delete_host(&self, ip: &str) -> Result<(), String> {
        let conn = self.open_connection()?;

        conn.execute("DELETE FROM discovered_hosts WHERE ip = ?1", [ip])
            .map_err(|e| format!("Failed to delete host: {}", e))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn setup_test_tracker() -> (HostTracker, String) {
        use std::sync::atomic::{AtomicU64, Ordering};
        // A nanosecond timestamp alone isn't a reliable uniqueness guarantee
        // (clock resolution can be coarser than 1ns, and concurrent test threads
        // can race), so a per-process counter is appended to rule out collisions.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let db_path = std::env::temp_dir()
            .join(format!("test_host_tracker_{}_{}.db", timestamp, seq))
            .to_string_lossy()
            .into_owned();

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn.execute_batch(include_str!("../migrations/006_discovered_hosts.sql"))
            .unwrap();
        drop(conn);

        (HostTracker::new(db_path.clone()), db_path)
    }

    fn cleanup(db_path: &str) {
        let _ = std::fs::remove_file(db_path);
    }

    fn make_scan_result(ip: &str) -> ScanResult {
        ScanResult {
            ip: ip.to_string(),
            is_alive: true,
            latency_ms: Some(5),
            open_ports: vec![22, 80],
            hostname: Some("test-host".to_string()),
            mac_address: None,
            device_type: "server".to_string(),
            services: vec![
                ServiceInfo {
                    port: 22,
                    protocol: "tcp".to_string(),
                    service: "ssh".to_string(),
                    version: Some("OpenSSH 8.9".to_string()),
                },
                ServiceInfo {
                    port: 80,
                    protocol: "tcp".to_string(),
                    service: "http".to_string(),
                    version: None,
                },
            ],
            vendor: None,
            last_seen: 1700000000,
        }
    }

    #[test]
    fn test_save_and_get_host() {
        let (tracker, db_path) = setup_test_tracker();
        let scan = make_scan_result("192.168.1.10");

        let id = tracker.save_host(&scan).unwrap();
        assert!(!id.is_empty());

        let host = tracker.get_host("192.168.1.10").unwrap().unwrap();
        assert_eq!(host.ip, "192.168.1.10");
        assert_eq!(host.hostname, Some("test-host".to_string()));
        assert_eq!(host.device_type, "server");
        assert_eq!(host.services.len(), 2);
        assert_eq!(host.scan_count, 1);

        cleanup(&db_path);
    }

    #[test]
    fn test_save_host_updates_on_rescan() {
        let (tracker, db_path) = setup_test_tracker();
        let scan = make_scan_result("192.168.1.10");

        tracker.save_host(&scan).unwrap();
        tracker.save_host(&scan).unwrap();

        let host = tracker.get_host("192.168.1.10").unwrap().unwrap();
        assert_eq!(host.scan_count, 2);

        cleanup(&db_path);
    }

    #[test]
    fn test_list_hosts() {
        let (tracker, db_path) = setup_test_tracker();

        tracker
            .save_host(&make_scan_result("192.168.1.10"))
            .unwrap();
        tracker
            .save_host(&make_scan_result("192.168.1.11"))
            .unwrap();
        tracker
            .save_host(&make_scan_result("192.168.1.12"))
            .unwrap();

        let all = tracker.list_hosts(None).unwrap();
        assert_eq!(all.len(), 3);

        let limited = tracker.list_hosts(Some(2)).unwrap();
        assert_eq!(limited.len(), 2);

        cleanup(&db_path);
    }


    #[test]
    fn test_delete_host() {
        let (tracker, db_path) = setup_test_tracker();

        tracker
            .save_host(&make_scan_result("192.168.1.10"))
            .unwrap();
        assert!(tracker.get_host("192.168.1.10").unwrap().is_some());

        tracker.delete_host("192.168.1.10").unwrap();
        assert!(tracker.get_host("192.168.1.10").unwrap().is_none());

        cleanup(&db_path);
    }

    #[test]
    fn test_get_nonexistent_host() {
        let (tracker, db_path) = setup_test_tracker();

        let result = tracker.get_host("10.0.0.99").unwrap();
        assert!(result.is_none());

        cleanup(&db_path);
    }

    /// A rescan refreshes the mutable fields and bumps the scan count, but the original
    /// sighting (first_seen) is kept.
    #[test]
    fn rescan_refreshes_fields_but_keeps_first_seen() {
        let (tracker, db_path) = setup_test_tracker();
        let mut scan = make_scan_result("192.168.1.20");
        scan.last_seen = 1_700_000_000;
        tracker.save_host(&scan).unwrap();

        let mut rescan = make_scan_result("192.168.1.20");
        rescan.hostname = Some("renamed-host".to_string());
        rescan.device_type = "workstation".to_string();
        rescan.vendor = Some("Acme".to_string());
        rescan.mac_address = Some("aa:bb:cc:dd:ee:ff".to_string());
        rescan.last_seen = 1_700_000_999;
        tracker.save_host(&rescan).unwrap();

        let host = tracker.get_host("192.168.1.20").unwrap().unwrap();
        assert_eq!(host.first_seen, 1_700_000_000, "first_seen is the original sighting");
        assert_eq!(host.last_seen, 1_700_000_999);
        assert_eq!(host.hostname.as_deref(), Some("renamed-host"));
        assert_eq!(host.device_type, "workstation");
        assert_eq!(host.vendor.as_deref(), Some("Acme"));
        assert_eq!(host.mac_address.as_deref(), Some("aa:bb:cc:dd:ee:ff"));
        assert_eq!(host.scan_count, 2);

        cleanup(&db_path);
    }

    /// The inventory list is most-recent-first (what the UI promises).
    #[test]
    fn list_hosts_is_most_recent_first() {
        let (tracker, db_path) = setup_test_tracker();
        for (ip, last_seen) in [
            ("192.168.1.30", 1_700_000_100),
            ("192.168.1.31", 1_700_000_300),
            ("192.168.1.32", 1_700_000_200),
        ] {
            let mut scan = make_scan_result(ip);
            scan.last_seen = last_seen;
            tracker.save_host(&scan).unwrap();
        }
        let ips: Vec<String> = tracker.list_hosts(None).unwrap().into_iter().map(|h| h.ip).collect();
        assert_eq!(ips, ["192.168.1.31", "192.168.1.32", "192.168.1.30"]);

        cleanup(&db_path);
    }

    /// Migration 006 cascades: deleting a host must not leave its services behind.
    #[test]
    fn delete_host_cascades_its_services() {
        let (tracker, db_path) = setup_test_tracker();
        tracker.save_host(&make_scan_result("192.168.1.40")).unwrap();
        tracker.delete_host("192.168.1.40").unwrap();

        let conn = Connection::open(&db_path).unwrap();
        let (hosts, services): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM discovered_hosts), (SELECT COUNT(*) FROM host_services)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((hosts, services), (0, 0), "no orphan services after delete");

        cleanup(&db_path);
    }
}
