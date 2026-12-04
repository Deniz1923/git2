//! ASCII history graph state machine.
//!
//! This is a port of Git's `graph.c` renderer for the no-color, no-truncation case: it tracks the
//! branch columns, emits the pre-commit expansion rows for octopus merges, and collapses columns
//! after a commit so the result is byte-identical to `git log --graph`.

// This is a direct port of C code that models columns as signed and unsigned `int`s.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

use crate::object::GitOid;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Padding,
    Skip,
    PreCommit,
    Commit,
    PostMerge,
    Collapsing,
}

#[derive(Debug, Clone, Copy, Default)]
struct Column {
    commit: Option<GitOid>,
    is_merge_parent: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Graph {
    commit: Option<GitOid>,
    parents: Vec<GitOid>,
    num_parents: usize,
    width: usize,
    expansion_row: usize,
    state: State,
    prev_state: State,
    commit_index: usize,
    prev_commit_index: usize,
    merge_layout: i32,
    edges_added: i32,
    prev_edges_added: i32,
    num_columns: usize,
    num_new_columns: usize,
    mapping_size: usize,
    columns: Vec<Column>,
    new_columns: Vec<Column>,
    mapping: Vec<i32>,
    old_mapping: Vec<i32>,
}

struct Line {
    buf: Vec<u8>,
    width: usize,
}

impl Line {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            width: 0,
        }
    }

    fn add(&mut self, byte: u8) {
        self.buf.push(byte);
        self.width += 1;
    }

    fn add_repeat(&mut self, byte: u8, count: usize) {
        self.buf.extend(std::iter::repeat_n(byte, count));
        self.width += count;
    }

    fn add_str(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        self.width += bytes.len();
    }
}

impl Graph {
    pub(crate) fn new() -> Self {
        Self {
            columns: vec![Column::default(); 30],
            new_columns: vec![Column::default(); 30],
            mapping: vec![-1; 60],
            old_mapping: vec![-1; 60],
            ..Self::default()
        }
    }

    fn ensure_capacity(&mut self, columns: usize) {
        if self.columns.len() >= columns {
            return;
        }
        let mut capacity = self.columns.len().max(1);
        while capacity < columns {
            capacity *= 2;
        }
        self.columns.resize(capacity, Column::default());
        self.new_columns.resize(capacity, Column::default());
        self.mapping.resize(capacity * 2, -1);
        self.old_mapping.resize(capacity * 2, -1);
    }

    fn find_new_column(&self, commit: GitOid) -> Option<usize> {
        (0..self.num_new_columns).find(|&index| self.new_columns[index].commit == Some(commit))
    }

    fn insert_into_new_columns(&mut self, commit: GitOid, idx: Option<usize>) {
        let initial_merge_layout = self.merge_layout;
        let index = if let Some(index) = self.find_new_column(commit) {
            index
        } else {
            let index = self.num_new_columns;
            self.num_new_columns += 1;
            self.new_columns[index].commit = Some(commit);
            self.new_columns[index].is_merge_parent = false;
            index
        };

        let mapping_index = if self.num_parents > 1 && idx.is_some() && self.merge_layout == -1 {
            let idx = idx.unwrap_or_default();
            let distance = idx as i32 - index as i32;
            let shift = if distance > 1 { 2 * distance - 3 } else { 1 };
            self.merge_layout = i32::from(distance <= 0);
            self.edges_added = self.num_parents as i32 + self.merge_layout - 2;
            let mapping_index = self.width as i32 + (self.merge_layout - 1) * shift;
            self.width += 2 * self.merge_layout as usize;
            mapping_index
        } else if self.edges_added > 0
            && self.width >= 2
            && index as i32 == self.mapping[self.width - 2]
        {
            self.edges_added = -1;
            (self.width - 2) as i32
        } else {
            let mapping_index = self.width as i32;
            self.width += 2;
            mapping_index
        };

        self.mapping[mapping_index as usize] = index as i32;

        if self.num_parents > 1 && initial_merge_layout >= 0 && idx.is_some() {
            self.new_columns[index].is_merge_parent = true;
        }
    }

    fn update_columns(&mut self) {
        std::mem::swap(&mut self.columns, &mut self.new_columns);
        self.num_columns = self.num_new_columns;
        self.num_new_columns = 0;

        let max_new_columns = self.num_columns + self.num_parents;
        self.ensure_capacity(max_new_columns);
        self.mapping_size = 2 * max_new_columns;
        for entry in &mut self.mapping[..self.mapping_size] {
            *entry = -1;
        }
        self.width = 0;
        self.prev_edges_added = self.edges_added;
        self.edges_added = 0;

        let commit = self.commit.expect("graph commit is set before update");
        let mut seen_this = false;
        let mut i = 0;
        while i <= self.num_columns {
            let column_commit = if i == self.num_columns {
                if seen_this {
                    break;
                }
                commit
            } else {
                self.columns[i].commit.expect("column has a commit")
            };

            if column_commit == commit {
                seen_this = true;
                self.commit_index = i;
                self.merge_layout = -1;
                let parents = self.parents.clone();
                for parent in parents {
                    self.insert_into_new_columns(parent, Some(i));
                }
                if self.num_parents == 0 {
                    self.width += 2;
                }
            } else {
                self.insert_into_new_columns(column_commit, None);
                let index = self
                    .find_new_column(column_commit)
                    .expect("inserted column exists");
                if self.columns[i].is_merge_parent {
                    self.new_columns[index].is_merge_parent = true;
                }
            }
            i += 1;
        }

        while self.mapping_size > 1 && self.mapping[self.mapping_size - 1] < 0 {
            self.mapping_size -= 1;
        }
    }

    fn num_dashed_parents(&self) -> usize {
        (self.num_parents as i32 + self.merge_layout - 3).max(0) as usize
    }

    fn num_expansion_rows(&self) -> usize {
        self.num_dashed_parents() * 2
    }

    fn needs_pre_commit_line(&self) -> bool {
        self.num_parents >= 3
            && self.commit_index + 1 < self.num_columns
            && self.expansion_row < self.num_expansion_rows()
    }

    fn mapping_correct(&self) -> bool {
        (0..self.mapping_size).all(|i| {
            let target = self.mapping[i];
            target < 0 || target == (i / 2) as i32
        })
    }

    fn update_state(&mut self, state: State) {
        self.prev_state = self.state;
        self.state = state;
    }

    fn pad_horizontally(&self, line: &mut Line) {
        if line.width < self.width {
            line.add_repeat(b' ', self.width - line.width);
        }
    }

    pub(crate) fn update(&mut self, commit: GitOid, parents: &[GitOid]) {
        self.commit = Some(commit);
        self.parents.clear();
        self.parents.extend_from_slice(parents);
        self.num_parents = self.parents.len();
        self.prev_commit_index = self.commit_index;
        self.update_columns();
        self.expansion_row = 0;
        self.state = if self.state != State::Padding {
            State::Skip
        } else if self.needs_pre_commit_line() {
            State::PreCommit
        } else {
            State::Commit
        };
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.state == State::Padding
    }

    /// Emit every pending line up to and including the current commit line.
    ///
    /// Returns the commit-line graph prefix. Lines emitted before it are appended to `out` with
    /// trailing newlines.
    pub(crate) fn show_until_commit(&mut self, out: &mut Vec<u8>) -> Vec<u8> {
        loop {
            let (line, shown) = self.next_line();
            if shown {
                return line;
            }
            out.extend_from_slice(&line);
            out.push(b'\n');
        }
    }

    /// Prefix for one continuation line of the current commit's text.
    pub(crate) fn padding_line(&mut self) -> Vec<u8> {
        if self.state != State::Commit {
            return self.next_line().0;
        }
        let mut line = Line::new();
        let commit = self.commit;
        for i in 0..self.num_columns {
            let column = self.columns[i];
            line.add(b'|');
            if column.commit == commit && self.num_parents > 2 {
                line.add_repeat(b' ', (self.num_parents - 2) * 2);
            } else {
                line.add(b' ');
            }
            let _ = i;
        }
        self.pad_horizontally(&mut line);
        self.prev_state = State::Padding;
        line.buf
    }

    /// Emit the remaining post-commit graph rows, each separated by a newline.
    ///
    /// The caller supplies the newline after the final row when its text ended with one.
    pub(crate) fn show_remainder(&mut self, out: &mut Vec<u8>) {
        if self.is_finished() {
            return;
        }
        loop {
            let (line, _) = self.next_line();
            out.extend_from_slice(&line);
            if self.is_finished() {
                break;
            }
            out.push(b'\n');
        }
    }

    fn next_line(&mut self) -> (Vec<u8>, bool) {
        let mut line = Line::new();
        let shown = match self.state {
            State::Padding => {
                for index in 0..self.num_new_columns {
                    line.add(b'|');
                    let _ = index;
                    line.add(b' ');
                }
                false
            }
            State::Skip => {
                line.add_str(b"...");
                if self.needs_pre_commit_line() {
                    self.update_state(State::PreCommit);
                } else {
                    self.update_state(State::Commit);
                }
                false
            }
            State::PreCommit => {
                let mut seen_this = false;
                for i in 0..self.num_columns {
                    let column = self.columns[i];
                    if column.commit == self.commit {
                        seen_this = true;
                        line.add(b'|');
                        line.add_repeat(b' ', self.expansion_row);
                    } else if seen_this && self.expansion_row == 0 {
                        if self.prev_state == State::PostMerge && self.prev_commit_index < i {
                            line.add(b'\\');
                        } else {
                            line.add(b'|');
                        }
                    } else if seen_this && self.expansion_row > 0 {
                        line.add(b'\\');
                    } else {
                        line.add(b'|');
                    }
                    line.add(b' ');
                }
                self.expansion_row += 1;
                if !self.needs_pre_commit_line() {
                    self.update_state(State::Commit);
                }
                false
            }
            State::Commit => {
                self.output_commit_line(&mut line);
                if self.num_parents > 1 {
                    self.update_state(State::PostMerge);
                } else if self.mapping_correct() {
                    self.update_state(State::Padding);
                } else {
                    self.update_state(State::Collapsing);
                }
                true
            }
            State::PostMerge => {
                self.output_post_merge_line(&mut line);
                if self.mapping_correct() {
                    self.update_state(State::Padding);
                } else {
                    self.update_state(State::Collapsing);
                }
                false
            }
            State::Collapsing => {
                self.output_collapsing_line(&mut line);
                if self.mapping_correct() {
                    self.update_state(State::Padding);
                }
                false
            }
        };
        self.pad_horizontally(&mut line);
        (line.buf, shown)
    }

    fn output_commit_line(&mut self, line: &mut Line) {
        let mut seen_this = false;
        let mut i = 0;
        while i <= self.num_columns {
            let column_commit = if i == self.num_columns {
                if seen_this {
                    break;
                }
                self.commit.expect("graph commit is set")
            } else {
                self.columns[i].commit.expect("column has a commit")
            };

            if column_commit == self.commit.expect("graph commit is set") {
                seen_this = true;
                line.add(b'*');
                if self.num_parents > 2 {
                    self.draw_octopus_merge(line);
                }
            } else if seen_this && self.edges_added > 1 {
                line.add(b'\\');
            } else if seen_this && self.edges_added == 1 {
                if self.prev_state == State::PostMerge
                    && self.prev_edges_added > 0
                    && self.prev_commit_index < i
                {
                    line.add(b'\\');
                } else {
                    line.add(b'|');
                }
            } else if self.prev_state == State::Collapsing
                && self.old_mapping[2 * i + 1] == i as i32
                && self.mapping[2 * i] < i as i32
            {
                line.add(b'/');
            } else {
                line.add(b'|');
            }
            line.add(b' ');
            i += 1;
        }
    }

    fn draw_octopus_merge(&self, line: &mut Line) {
        for i in 0..self.num_dashed_parents() {
            let mapping_index = (self.commit_index + i + 2) * 2;
            let column = self.mapping[mapping_index] as usize;
            let _ = column;
            line.add(b'-');
            line.add(if i == self.num_dashed_parents() - 1 {
                b'.'
            } else {
                b'-'
            });
        }
    }

    fn output_post_merge_line(&mut self, line: &mut Line) {
        const MERGE_CHARS: [u8; 3] = *b"/|\\";
        let first_parent = self.parents.first().copied();
        let mut seen_this = false;
        let mut i = 0;
        while i <= self.num_columns {
            let column_commit = if i == self.num_columns {
                if seen_this {
                    break;
                }
                self.commit.expect("graph commit is set")
            } else {
                self.columns[i].commit.expect("column has a commit")
            };

            if column_commit == self.commit.expect("graph commit is set") {
                seen_this = true;
                let mut index = self.merge_layout as usize;
                for parent in self.parents.clone() {
                    let parent_column = self
                        .find_new_column(parent)
                        .expect("merge parent has a column");
                    let _ = parent_column;
                    line.add(MERGE_CHARS[index]);
                    if index == 2 {
                        if self.edges_added > 0 || parent != *self.parents.last().expect("parents")
                        {
                            line.add(b' ');
                        }
                    } else {
                        index += 1;
                    }
                }
                if self.edges_added == 0 {
                    line.add(b' ');
                }
            } else if seen_this {
                if self.edges_added > 0 {
                    line.add(b'\\');
                } else {
                    line.add(b'|');
                }
                line.add(b' ');
            } else {
                line.add(b'|');
                if self.merge_layout != 0 || i + 1 != self.commit_index {
                    line.add(b' ');
                }
            }
            let _ = first_parent;
            i += 1;
        }
    }

    fn output_collapsing_line(&mut self, line: &mut Line) {
        std::mem::swap(&mut self.mapping, &mut self.old_mapping);
        for entry in &mut self.mapping[..self.mapping_size] {
            *entry = -1;
        }

        let mut used_horizontal = false;
        let mut horizontal_edge: Option<usize> = None;
        let mut horizontal_edge_target: i32 = -1;

        for i in 0..self.mapping_size {
            let target = self.old_mapping[i];
            if target < 0 {
                continue;
            }
            if target * 2 == i as i32 {
                self.mapping[i] = target;
            } else if i > 0 && self.mapping[i - 1] < 0 {
                self.mapping[i - 1] = target;
                if horizontal_edge.is_none() {
                    horizontal_edge = Some(i);
                    horizontal_edge_target = target;
                    let mut j = target as usize * 2 + 3;
                    while j < i.saturating_sub(2) {
                        self.mapping[j] = target;
                        j += 2;
                    }
                }
            } else if i > 0 && self.mapping[i - 1] == target {
                // Already connected to the same parent through the column to the left.
            } else if i >= 2 {
                self.mapping[i - 2] = target;
                if horizontal_edge.is_none() {
                    horizontal_edge_target = target;
                    horizontal_edge = Some(i - 1);
                    let mut j = target as usize * 2 + 3;
                    while j < i - 2 {
                        self.mapping[j] = target;
                        j += 2;
                    }
                }
            }
        }

        self.old_mapping[..self.mapping_size].copy_from_slice(&self.mapping[..self.mapping_size]);
        if self.mapping[self.mapping_size - 1] < 0 {
            self.mapping_size -= 1;
        }

        for i in 0..self.mapping_size {
            let target = self.mapping[i];
            if target < 0 {
                line.add(b' ');
            } else if target * 2 == i as i32 {
                line.add(b'|');
            } else if Some(target) == Some(horizontal_edge_target)
                && horizontal_edge.is_some_and(|edge| i != edge - 1)
            {
                if i != target as usize * 2 + 3 {
                    self.mapping[i] = -1;
                }
                used_horizontal = true;
                line.add(b'_');
            } else {
                if used_horizontal && horizontal_edge.is_some_and(|edge| i < edge) {
                    self.mapping[i] = -1;
                }
                line.add(b'/');
            }
        }
    }
}
