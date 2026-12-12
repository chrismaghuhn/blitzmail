//! Deterministic mock mailbox for demo mode.
//!
//! Produces a realistic mix of German and English mails across all folders.
//! Demo mode stores them in its own SQLite cache, so the UI can be tried out
//! (and stress-tested with `--mock-count 50000`) without an IMAP account. All
//! people and companies are fictional.

use chrono::{Duration, Local};

use super::{Contact, Folder, NewMail};

/// The demo account: sender of everything in "Sent", recipient of the rest.
pub fn me() -> Contact {
    Contact::new("Me", "me@example.com")
}

/// Generates `count` mails, newest first. The content is the same on every run
/// (fixed seed); only the dates are relative to "now".
pub fn generate(count: usize) -> Vec<NewMail> {
    let mut rng = Rng(0x5EED_B117_2026);
    let mut date = Local::now() - Duration::minutes(2);
    let mut emails = Vec::with_capacity(count);

    for ix in 0..count {
        // Recent mails are dense, older ones spread out over hours.
        let max_gap = if ix < 20 { 90 } else { 400 };
        date -= Duration::minutes(3 + rng.below(max_gap) as i64);

        let folder = match rng.below(100) {
            0..=64 => Folder::Inbox,
            65..=78 => Folder::Sent,
            79..=95 => Folder::Archive,
            _ => Folder::Trash,
        };
        let vars = Vars {
            number: 1000 + rng.below(9000),
            amount: format!("{},{:02}", 9 + rng.below(190), rng.below(100)),
        };

        let (from, to, subject, body) = if folder == Folder::Sent {
            let (subject, body) = *rng.pick(SENT);
            let recipient = person(rng.pick(PEOPLE));
            let body = vars.fill(body, "", first_name(&recipient));
            (me(), recipient, vars.fill(subject, "", ""), body)
        } else {
            let template = rng.pick(RECEIVED);
            let sender = match template.from {
                Some(fixed) => person(&fixed),
                None => person(rng.pick(PEOPLE)),
            };
            let body = vars.fill(template.body, first_name(&sender), "");
            let subject = vars.fill(template.subject, first_name(&sender), "");
            (sender, me(), subject, body)
        };

        let unread_percent = if ix < 12 { 75 } else { 18 };
        let unread = folder == Folder::Inbox && rng.below(100) < unread_percent;

        emails.push(NewMail {
            folder,
            from,
            to: vec![to],
            subject,
            body,
            date,
            unread,
        });
    }
    emails
}

fn person(&(name, email): &(&str, &str)) -> Contact {
    Contact::new(name, email)
}

fn first_name(contact: &Contact) -> &str {
    contact.name.split_whitespace().next().unwrap_or_default()
}

/// Per-mail values substituted into the templates.
struct Vars {
    number: usize,
    amount: String,
}

impl Vars {
    fn fill(&self, text: &str, sender: &str, recipient: &str) -> String {
        text.replace("{first}", sender)
            .replace("{to}", recipient)
            .replace("{n}", &self.number.to_string())
            .replace("{amount}", &self.amount)
    }
}

/// SplitMix64: tiny, fast and good enough for mock data.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

const PEOPLE: &[(&str, &str)] = &[
    ("Lena Hoffmann", "lena.hoffmann@example.com"),
    ("Jonas Weber", "jonas.weber@example.com"),
    ("Mara Schulz", "mara@example.org"),
    ("Tobias Klein", "tobias.klein@example.net"),
    ("Sarah Becker", "sarah.becker@example.com"),
    ("Felix Wagner", "felix@example.org"),
    ("Nina Fischer", "nina.fischer@example.com"),
    ("David Meyer", "david.meyer@example.net"),
    ("Hannah Wolf", "hannah.wolf@example.com"),
    ("Paul Richter", "paul.richter@example.org"),
    ("Emily Carter", "emily.carter@example.com"),
    ("Lucas Martin", "lucas.martin@example.net"),
    ("Aylin Demir", "aylin.demir@example.com"),
    ("Moritz Braun", "moritz.braun@example.org"),
];

struct Template {
    /// Fixed sender (newsletters, notifications); `None` picks a random person.
    from: Option<(&'static str, &'static str)>,
    subject: &'static str,
    body: &'static str,
}

const RECEIVED: &[Template] = &[
    Template {
        from: None,
        subject: "Quartalsplanung Q1 – Agenda",
        body: "Hallo zusammen,\n\nanbei die Agenda für unsere Quartalsplanung am Donnerstag:\n\n1. Rückblick auf das letzte Quartal\n2. Ziele und Prioritäten für Q1\n3. Ressourcen und Hiring\n4. Offene Punkte\n\nBitte tragt eure Themen bis Mittwochabend ins gemeinsame Dokument ein.\n\nViele Grüße\n{first}",
    },
    Template {
        from: None,
        subject: "Re: Code-Review für den Sync-Worker",
        body: "Hi,\n\nich habe mir den PR angeschaut – sieht insgesamt gut aus. Zwei Anmerkungen:\n\n- Der IDLE-Timeout sollte unter 29 Minuten liegen, sonst trennen manche Server die Verbindung.\n- Beim Reconnect fehlt noch ein exponentielles Backoff.\n\nAnsonsten von meiner Seite LGTM.\n\n{first}\n\n> Am Montag schrieb Me:\n> Kannst du bis Mittwoch einen Blick auf den Sync-Worker werfen?",
    },
    Template {
        from: None,
        subject: "Mittagessen morgen?",
        body: "Hey,\n\nhast du morgen Zeit für ein Mittagessen? Ich dachte an den Italiener um die Ecke, so gegen 12:30.\n\nLG\n{first}",
    },
    Template {
        from: Some(("Rustacean Weekly", "newsletter@example.org")),
        subject: "Rustacean Weekly #{n}: async closures in practice",
        body: "This week in the ecosystem:\n\n* A deep dive into async closures in practice\n* Faster incremental builds on Windows\n* Five crates for building native desktop UIs\n* Job board: 14 new Rust positions\n\nThanks for reading!\nThe Rustacean Weekly team",
    },
    Template {
        from: Some(("CI Pipeline", "ci@example.com")),
        subject: "Build failed: main #{n}",
        body: "Pipeline ci/windows failed on main.\n\nJob:    test (x86_64-pc-windows-msvc)\nStep:   cargo test --workspace\nResult: 1 failed, 214 passed\n\nfailures:\n    db::tests::fts_rank_order\n\nView the full log in the CI dashboard.",
    },
    Template {
        from: Some(("CI Pipeline", "ci@example.com")),
        subject: "Build passed: main #{n}",
        body: "All checks passed on main.\n\ncheck   ok  (1m 12s)\nclippy  ok  (2m 03s)\ntest    ok  (4m 41s)\n\nArtifacts are available for 7 days.",
    },
    Template {
        from: Some(("Stadtwerke Musterstadt", "kundenservice@example.net")),
        subject: "Ihre Rechnung für diesen Monat",
        body: "Sehr geehrte Kundin, sehr geehrter Kunde,\n\nIhre aktuelle Rechnung über {amount} EUR steht ab sofort im Kundenportal bereit. Der Betrag wird zum 15. des Monats per Lastschrift eingezogen.\n\nRechnungsnummer: RE-2026-{n}\n\nMit freundlichen Grüßen\nIhre Stadtwerke Musterstadt",
    },
    Template {
        from: Some(("Paketdienst", "versand@example.com")),
        subject: "Deine Sendung ist unterwegs",
        body: "Hallo,\n\ndeine Sendung mit der Nummer 003404{n}17 wurde an unseren Zusteller übergeben.\n\nVoraussichtliche Zustellung: morgen zwischen 10:00 und 14:00 Uhr. Du kannst den Zustelltermin bis 8:00 Uhr am Zustelltag noch ändern.\n\nDein Paketdienst-Team",
    },
    Template {
        from: None,
        subject: "Design review: new reading pane",
        body: "Hi all,\n\nI've uploaded the latest mockups for the reading pane. Key changes:\n\n- Larger subject line and a tighter header block\n- Plain-text rendering with folded quotes\n- Keyboard hints in the status bar\n\nFeedback welcome before Friday.\n\nThanks,\n{first}",
    },
    Template {
        from: None,
        subject: "Einladung: Sprint-Retro am Freitag",
        body: "Hallo Team,\n\nam Freitag um 15:00 machen wir unsere Sprint-Retro. Format diesmal: Start / Stop / Continue.\n\nRaum: Berlin 2 oder remote über den üblichen Link.\n\nBis dann!\n{first}",
    },
    Template {
        from: None,
        subject: "Re: Urlaubsplanung Sommer",
        body: "Hi,\n\nfür mich passt die zweite Augusthälfte am besten. Die ersten beiden Wochen bin ich schon mit der Familie an der Ostsee.\n\nKönnen wir das bis Ende des Monats fix machen?\n\nDanke dir\n{first}\n\n> Bitte tragt eure Urlaubswünsche bis Freitag in den Kalender ein.",
    },
    Template {
        from: Some(("Cloud Billing", "billing@example.com")),
        subject: "Your invoice is ready",
        body: "Hello,\n\nyour invoice for this billing period is now available.\n\nCompute   {amount} EUR\nStorage   3,20 EUR\nNetwork   0,84 EUR\n\nThe total will be charged to your payment method on file in 3 days.\n\nCloud Billing",
    },
    Template {
        from: None,
        subject: "Coffee chat next week?",
        body: "Hey,\n\nit's been a while! Would you be up for a quick coffee chat next week? Tuesday or Thursday afternoon would work for me.\n\nCheers,\n{first}",
    },
    Template {
        from: Some(("Praxis Dr. Sommer", "termine@example.org")),
        subject: "Erinnerung: Ihr Termin am Dienstag",
        body: "Guten Tag,\n\nwir möchten Sie an Ihren Termin am Dienstag um 09:40 Uhr erinnern.\n\nFalls Sie den Termin nicht wahrnehmen können, sagen Sie bitte mindestens 24 Stunden vorher ab.\n\nIhr Praxisteam",
    },
    Template {
        from: Some(("Bahnreise Service", "reise@example.net")),
        subject: "Ihre Reiseverbindung nach München",
        body: "Guten Tag,\n\nvielen Dank für Ihre Buchung. Ihre Verbindung:\n\nHamburg Hbf 07:24 → München Hbf 13:31\nWagen 9, Platz 54 (Fenster)\n\nAuftragsnummer: {n}-XK\n\nGute Reise!\nIhr Bahnreise Service",
    },
    Template {
        from: None,
        subject: "PR #{n}: Virtualized mail list",
        body: "Hi,\n\nI just merged the virtualized mail list. Scrolling through 50k rows now stays at a stable frame rate in release builds.\n\nFollow-ups:\n- Keep the selection visible when the window is resized\n- Prefetch bodies for the next five rows\n\n{first}",
    },
    Template {
        from: None,
        subject: "Fotos vom Wochenende",
        body: "Hallo!\n\nHier wie versprochen der Link zu den Fotos vom Wochenende. War echt schön mit euch – nächstes Mal unbedingt wieder an den See.\n\nLiebe Grüße\n{first}",
    },
    Template {
        from: None,
        subject: "Feedback zum Prototypen",
        body: "Hi,\n\nich habe den Prototypen gestern Abend ausprobiert. Erster Eindruck: extrem flott! Die Navigation mit j/k fühlt sich sofort natürlich an.\n\nWas mir noch fehlt:\n- Ein Undo nach dem Archivieren\n- Eine Anzeige, wie viele Mails ungelesen sind\n\nGrüße\n{first}",
    },
    Template {
        from: Some(("Streaming Plus", "no-reply@example.com")),
        subject: "Your subscription renews soon",
        body: "Hi there,\n\njust a heads-up: your yearly subscription renews in 7 days for {amount} EUR.\n\nNo action is needed if you'd like to continue. You can manage your plan anytime in your account settings.\n\nThe Streaming Plus team",
    },
    Template {
        from: None,
        subject: "Frage zum Vertrag",
        body: "Hallo,\n\nkurze Frage zum Rahmenvertrag: Ist die Kündigungsfrist von drei Monaten zum Quartalsende oder zum Monatsende gemeint? In Paragraph 7 ist das nicht ganz eindeutig.\n\nDanke und viele Grüße\n{first}",
    },
    Template {
        from: Some(("Team Calendar", "calendar@example.com")),
        subject: "Updated invitation: Weekly sync",
        body: "The event \"Weekly sync\" has been updated.\n\nWhen:  Mondays, 10:00 – 10:30\nWhere: Video call\n\nChange: the meeting now starts 30 minutes earlier.",
    },
    Template {
        from: None,
        subject: "Re: Angebot Website-Relaunch",
        body: "Hallo,\n\ndanke für das Angebot. Wir haben intern darüber gesprochen und würden gerne mit Variante B starten. Können Sie uns bis nächste Woche einen Zeitplan schicken?\n\nBeste Grüße\n{first}\n\n> Anbei unser Angebot für den Relaunch in zwei Varianten.",
    },
];

const SENT: &[(&str, &str)] = &[
    (
        "Re: Mittagessen morgen?",
        "Hi {to},\n\ngerne! 12:30 passt mir gut. Bis morgen!\n\nViele Grüße",
    ),
    (
        "Notes from today's call",
        "Hi {to},\n\nquick summary of what we agreed on:\n\n- Ship the prototype to five testers next week\n- Collect feedback in the shared doc\n- Decide on the sync strategy by Friday\n\nThanks!",
    ),
    (
        "Re: Feedback zum Prototypen",
        "Hi {to},\n\ndanke für das Feedback! Undo nach dem Archivieren kommt als Nächstes auf die Liste.\n\nGruß",
    ),
    (
        "Angebot für das Projekt",
        "Hallo {to},\n\nanbei wie besprochen unser Angebot. Bei Fragen melde dich jederzeit.\n\nViele Grüße",
    ),
    (
        "Re: Coffee chat next week?",
        "Hi {to},\n\nThursday at 3 pm works great. See you then!\n\nBest",
    ),
    (
        "Unterlagen für Montag",
        "Hallo {to},\n\nhier die Unterlagen für das Meeting am Montag. Die Präsentation schicke ich separat.\n\nLG",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_requested_count_newest_first() {
        let emails = generate(500);
        assert_eq!(emails.len(), 500);
        assert!(emails.windows(2).all(|pair| pair[0].date > pair[1].date));
        assert!(emails.iter().any(|email| email.unread));
        for folder in Folder::ALL {
            assert!(emails.iter().any(|email| email.folder == folder));
        }
    }

    #[test]
    fn is_deterministic_and_fills_placeholders() {
        let first: Vec<_> = generate(50).into_iter().map(|e| e.subject).collect();
        let second: Vec<_> = generate(50).into_iter().map(|e| e.subject).collect();
        assert_eq!(first, second);
        for email in generate(300) {
            assert!(!email.subject.contains('{'), "{}", email.subject);
            assert!(!email.body.contains('{'), "{}", email.body);
        }
    }
}
