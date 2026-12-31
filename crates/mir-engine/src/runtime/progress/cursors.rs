//! A sparse cursor map in the same UUID order as the migration reader.
//! Reuse storage sized by the largest prepared scene rather than placing
//! every graph's locals on the native game thread's stack.
use serde::{
    Deserialize, Serialize,
    de::{DeserializeSeed, MapAccess, Visitor},
};
use std::fmt;
use uuid::Uuid;

pub(in crate::runtime) struct Cursors<T>(Vec<(Uuid, T)>);

impl<T> Default for Cursors<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Cursors<T> {
    pub(in crate::runtime) fn reserve(&mut self, count: usize) {
        self.0.clear();
        self.0.reserve_exact(count);
    }

    pub(in crate::runtime) fn replace(&mut self, values: impl Iterator<Item = (Uuid, T)>) {
        self.0.clear();
        self.0.extend(values);
        self.0.sort_unstable_by_key(|entry| entry.0);
    }

    pub(in crate::runtime) fn get(&self, id: &Uuid) -> Option<&T> {
        self.0
            .binary_search_by_key(id, |entry| entry.0)
            .ok()
            .map(|index| &self.0[index].1)
    }
}

impl<T: Serialize> Serialize for Cursors<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(id, value)| (id, value)))
    }
}

// The migration reader still accepts arbitrary key order, with the same
// duplicate handling as before. Only prepared loads require canonical keys.
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Cursors<T> {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        let values = std::collections::BTreeMap::<Uuid, T>::deserialize(decoder)?;
        Ok(Self(values.into_iter().collect()))
    }
}

pub(in crate::runtime) struct Clock<'a, T> {
    pub(in crate::runtime) tick: &'a mut u64,
    pub(in crate::runtime) real_tick: &'a mut u64,
    pub(in crate::runtime) key: &'static str,
    pub(in crate::runtime) entries: &'a mut Cursors<T>,
}

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for Clock<'_, T> {
    type Value = bool;
    fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<bool, D::Error> {
        decoder.deserialize_map(self)
    }
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for Clock<'_, T> {
    type Value = bool;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("clock with saved cursors")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        if map.next_key::<&str>()? != Some("tick") {
            return Ok(false);
        }
        *self.tick = map.next_value()?;
        if map.next_key::<&str>()? != Some("real_tick") {
            return Ok(false);
        }
        *self.real_tick = map.next_value()?;
        Ok(map.next_key::<&str>()? == Some(self.key)
            && map.next_value_seed(self.entries)?
            && map.next_key::<&str>()?.is_none())
    }
}

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for &mut Cursors<T> {
    type Value = bool;
    fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<bool, D::Error> {
        decoder.deserialize_map(self)
    }
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for &mut Cursors<T> {
    type Value = bool;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ordered saved cursors")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        self.0.clear();
        while let Some((key, value)) = map.next_entry::<Uuid, T>()? {
            if self.0.len() == self.0.capacity()
                || self.0.last().is_some_and(|(last, _)| *last >= key)
            {
                return Ok(false);
            }
            self.0.push((key, value));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_cursors_keep_map_order_and_do_not_grow_for_a_larger_slot() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let mut entries = Cursors::default();
        entries.reserve(2);
        entries.replace([(b, 4u64), (a, 3)].into_iter());
        let expected = std::collections::BTreeMap::from([(a, 3u64), (b, 4)]);
        let bytes = serde_json::to_vec(&entries).unwrap();
        assert_eq!(bytes, serde_json::to_vec(&expected).unwrap());
        let mut decoded = Cursors::<u64>::default();
        decoded.reserve(2);
        assert!(
            (&mut decoded)
                .deserialize(&mut serde_json::Deserializer::from_slice(&bytes))
                .unwrap()
        );
        assert_eq!(decoded.get(&a), Some(&3));
        assert_eq!(decoded.get(&b), Some(&4));

        let mut too_small = Cursors::<u64>::default();
        let result =
            (&mut too_small).deserialize(&mut serde_json::Deserializer::from_slice(&bytes));
        assert!(!matches!(result, Ok(true)));
        assert_eq!(too_small.0.capacity(), 0);
    }
}
