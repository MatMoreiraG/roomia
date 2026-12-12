/**
 * Entry point of the sample package.
 * Wires the store to the helpers.
 *
 * This second paragraph is not part of the file doc.
 */

import { add } from './util';
import type { Id } from "./types";
import { UserStore } from './models';
import 'reflect-metadata';
import express from 'express';
import config from 'util';

export * from './models/user';

/** Starts the app. */
export async function main(id: Id): Promise<void> {
  const store = new UserStore();
  store.save({ id, total: add(1, 2) });
}

function helper() {
  return config;
}

export const VERSION = '1.0.0';
