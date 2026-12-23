//! Tables in the subset of HTML supported by Qt, and paging through long ones.

use std::collections::VecDeque;
use std::fmt::Write;

use super::MAX_MESSAGE_LENGTH;
use super::html::length;

/// How many users' results are remembered
const MAX_PAGERS: usize = 100;

/// Limits for the visible characters of a row, in the order they're tried until a message is short enough
const ROW_LIMITS: [usize; 6] = [200, 100, 50, 25, 12, 5];

pub struct Table(String);

impl Table {
    /// Makes a table with a header on top of it, and optionally headers for its columns. All of them are HTML.
    pub fn new(header: &str, columns: &[&str]) -> Table {
        let mut html = format!(
            "<h2 style=\"margin-top:16px; margin-bottom:2px; margin-left:0px; margin-right:0px; \
             -qt-block-indent:0; text-indent:0px;\"><b><u><span style=\"font-size:x-large\">{header}</span></u></b></h2>\
             <table align=\"left\" border=\"0\" style=\"margin-top:0px; margin-bottom:0px; margin-left:0px; \
             margin-right:0px;\" cellspacing=\"2\" cellpadding=\"0\"><thead>"
        );
        if !columns.is_empty() {
            html.push_str("<tr>");
            for column in columns {
                let _ = write!(html, "<th align=\"left\">{column}</th>");
            }
            html.push_str("</tr>");
        }
        html.push_str("</thead><tbody>");
        Table(html)
    }

    /// Adds a row with a single cell, which is HTML, so anything else needs to be escaped beforehand.
    pub fn add_row(&mut self, cell: &str) {
        let _ = write!(self.0, "<tr><td><p>{cell}</p></td></tr>");
    }

    pub fn finish(mut self) -> String {
        self.0.push_str("</tbody></table>");
        self.0
    }
}

/// Calls `render` with a limit for the visible length of each row, which is lowered until Murmur accepts the message.
pub fn fit_rows(render: impl Fn(usize) -> String) -> String {
    let mut html = String::new();
    for limit in ROW_LIMITS {
        html = render(limit);
        if length(&html) <= MAX_MESSAGE_LENGTH {
            break;
        }
    }
    html
}

/// Remembers the results of each user's last list/search, for use with more/less.
#[derive(Default)]
pub struct Pagers(VecDeque<Pager>); // the most recently used one is last

struct Pager {
    user: String,
    rows: Vec<String>,
    /// First row of the page they're looking at
    start: usize,
}

/// Plain text rows and their numbers
pub type Page = Vec<(usize, String)>;

impl Pagers {
    /// Replaces the results of `user` and returns the first page.
    pub fn save(&mut self, user: &str, rows: Vec<String>, max_lines: usize) -> Page {
        self.0.retain(|pager| pager.user != user);
        if self.0.len() >= MAX_PAGERS {
            self.0.pop_front();
        }
        let pager = Pager {
            user: user.to_owned(),
            rows,
            start: 0,
        };
        let page = pager.page(max_lines);
        self.0.push_back(pager);
        page
    }

    /// Moves `user` to the next page, if there is one.
    pub fn more(&mut self, user: &str, max_lines: usize) -> Option<Page> {
        let pager = self.touch(user)?;
        let next = pager.start.saturating_add(max_lines);
        if next >= pager.rows.len() {
            return None;
        }
        pager.start = next;
        Some(pager.page(max_lines))
    }

    /// Moves `user` to the previous page, if there is one.
    pub fn less(&mut self, user: &str, max_lines: usize) -> Option<Page> {
        let pager = self.touch(user)?;
        if pager.start == 0 {
            return None;
        }
        pager.start = pager.start.saturating_sub(max_lines);
        Some(pager.page(max_lines))
    }

    fn touch(&mut self, user: &str) -> Option<&mut Pager> {
        let index = self.0.iter().position(|pager| pager.user == user)?;
        let pager = self.0.remove(index)?;
        self.0.push_back(pager);
        self.0.back_mut()
    }
}

impl Pager {
    fn page(&self, max_lines: usize) -> Page {
        self.rows
            .iter()
            .cloned()
            .enumerate()
            .skip(self.start)
            .take(max_lines)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str) -> Vec<String> {
        text.chars().map(String::from).collect()
    }

    fn text(page: Option<Page>) -> Option<String> {
        page.map(|page| {
            page.iter()
                .map(|(number, row)| format!("{number}{row}"))
                .collect::<Vec<_>>()
                .join(" ")
        })
    }

    #[test]
    fn more_and_less() {
        let mut pagers = Pagers::default();
        assert_eq!(
            text(Some(pagers.save("user", rows("abcdefghijkl"), 5))).unwrap(),
            "0a 1b 2c 3d 4e"
        );
        assert_eq!(pagers.less("user", 5), None);
        assert_eq!(text(pagers.more("user", 5)).unwrap(), "5f 6g 7h 8i 9j");
        assert_eq!(text(pagers.more("user", 5)).unwrap(), "10k 11l");
        assert_eq!(pagers.more("user", 5), None);
        assert_eq!(text(pagers.less("user", 5)).unwrap(), "5f 6g 7h 8i 9j");
        assert_eq!(text(pagers.less("user", 5)).unwrap(), "0a 1b 2c 3d 4e");
        assert_eq!(pagers.less("user", 5), None);

        pagers.save("user", rows("abc"), 5);
        assert_eq!(pagers.more("user", 5), None);
        assert_eq!(pagers.more("stranger", 5), None);
        assert_eq!(pagers.less("stranger", 5), None);
    }

    #[test]
    fn forgets_the_least_recently_used() {
        let mut pagers = Pagers::default();
        for user in 0..MAX_PAGERS {
            pagers.save(&user.to_string(), rows("abc"), 1);
        }
        pagers.more("0", 1).unwrap();
        pagers.save("1", rows("abc"), 1); // replaces rather than evicts
        assert_eq!(pagers.0.len(), MAX_PAGERS);
        pagers.save("new", rows("abc"), 1);
        assert_eq!(pagers.0.len(), MAX_PAGERS);
        assert!(pagers.more("2", 1).is_none());
        for user in ["0", "1", "3", "new"] {
            assert!(pagers.more(user, 1).is_some(), "{user}");
        }
    }

    #[test]
    fn table_structure() {
        let mut table = Table::new("Title", &["A"]);
        table.add_row("<b>x</b>");
        let html = table.finish();
        assert!(html.ends_with(
            "<thead><tr><th align=\"left\">A</th></tr></thead><tbody><tr><td><p><b>x</b></p></td></tr></tbody></table>"
        ));
        assert!(html.contains("<span style=\"font-size:x-large\">Title</span>"));
        assert!(Table::new("", &[]).finish().contains("<thead></thead><tbody></tbody>"));
    }
}
