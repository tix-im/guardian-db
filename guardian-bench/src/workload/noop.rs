//! The harness measuring itself: what remains is key choice, payload generation, pacing
//! and timing. Results of other kinds are only meaningful well above this.

use super::{Client, OpenOptions, Target, content_seed};
use crate::Result;
use crate::common::payload;
use std::hint::black_box;

pub struct Noop;

impl Target for Noop {
    type Client = Self;
    const PERSISTENT: bool = false;

    async fn open(_: &OpenOptions) -> Result<Self> {
        Ok(Self)
    }

    async fn client(&self) -> Result<Self> {
        Ok(Self)
    }

    async fn close(self) {}
}

impl Client for Noop {
    type Value = Vec<u8>;

    fn value(&self, index: u64, version: u64, bytes: usize) -> Vec<u8> {
        payload::bytes(content_seed(index, version), bytes)
    }

    async fn insert(&mut self, index: u64, value: Vec<u8>) -> Result<()> {
        black_box((index, value));
        Ok(())
    }

    async fn read(&mut self, index: u64) -> Result<bool> {
        black_box(index);
        Ok(true)
    }

    async fn update(&mut self, index: u64, value: Vec<u8>) -> Result<()> {
        black_box((index, value));
        Ok(())
    }

    async fn scan(&mut self, start: u64, count: usize) -> Result<usize> {
        Ok(black_box((start, count)).1)
    }

    async fn delete(&mut self, index: u64) -> Result<()> {
        black_box(index);
        Ok(())
    }
}
