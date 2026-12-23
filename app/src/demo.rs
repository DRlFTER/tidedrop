//! QS_DEMO=1: fake devices and transfers, to look at the windows without a
//! phone. A development aid; nothing uses it otherwise.

use super::*;

impl Hub {
    pub fn demo(&self) {
        {
            let mut m = self.model();
            m.searching = true;
            // Keeps this PC's real name out of screenshots
            m.view.device_name = "My PC".into();
            let dev = |id: &str, name: &str, kind: &'static str| Device {
                id: id.into(),
                name: name.into(),
                kind,
            };
            m.view.devices = vec![
                dev("1", "Galaxy S24", "phone"),
                dev("2", "Galaxy Tab S9 Ultra Long Name", "tablet"),
                dev("3", "Office laptop", "laptop"),
                dev("4", "Pixel", "phone"),
                dev("5", "Some device", "unknown"),
            ];
            let out = |id: &str, dev: &str, status, done| Transfer {
                id: id.into(),
                incoming: false,
                device_id: Some(dev.into()),
                peer: "x".into(),
                kind: "phone",
                status,
                files: vec!["a.zip".into()],
                paths: vec![],
                total_bytes: 100,
                done_bytes: done,
                pin: Some("4821".into()),
                description: None,
                text: None,
                wifi_pause: None,
                has_folder: false,
                copied: false,
            };
            m.view.transfers.push(out("o1", "1", Status::Active, 40));
            m.view.transfers.push(out("o2", "2", Status::Waiting, 0));
            m.view.transfers.push(out("o3", "3", Status::Done, 100));
            m.view.transfers.push(out("o4", "4", Status::Failed, 0));

            let inc = |id: &str,
                       peer: &str,
                       status,
                       files: Vec<String>,
                       paths: Vec<String>,
                       text| Transfer {
                id: id.into(),
                incoming: true,
                device_id: None,
                peer: peer.into(),
                kind: "phone",
                status,
                files,
                paths,
                total_bytes: 3_400_000,
                done_bytes: 1_200_000,
                pin: Some("1234".into()),
                description: None,
                text,
                wifi_pause: (status == Status::Asking).then(|| rqs_lib::channel::WifiPause {
                    network: "Home Wi-Fi".into(),
                    secs_shared: 115,
                    secs_paused: 34,
                }),
                has_folder: false,
                copied: status == Status::Done,
            };
            let png = concat!(env!("CARGO_MANIFEST_DIR"), "/icons/icon.png");
            m.view.transfers.push(inc(
                "i1",
                "Galaxy S24",
                Status::Asking,
                vec!["IMG_2024.jpg".into(), "b.png".into()],
                vec![],
                None,
            ));
            m.view.transfers.push(inc(
                "i2",
                "Pixel",
                Status::Active,
                vec!["video.mp4".into()],
                vec![],
                None,
            ));
            m.view.transfers.push(inc(
                "i3",
                "Tablet",
                Status::Done,
                vec!["photo.png".into()],
                vec![png.into()],
                None,
            ));
            m.view.transfers.push(inc(
                "i4",
                "Friend",
                Status::Done,
                vec![],
                vec![],
                Some(TextCard {
                    kind: "link",
                    preview: "https://example.com/some/very/long/link/that/keeps/going/and/going/for/a/while"
                        .into(),
                }),
            ));
            m.secrets.insert("i4".into(), "https://example.com".into());
            m.view.staged = vec![FileItem {
                path: "x".into(),
                name: "report.pdf".into(),
                size: 2_500_000,
                folder: false,
            }];
        }
        self.publish();
    }
}
