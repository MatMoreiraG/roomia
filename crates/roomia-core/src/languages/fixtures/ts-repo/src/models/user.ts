import {
  add,
} from '../util';
import type { Id } from 'types';

/** A stored user. */
export interface User {
  id: Id;
  total: number;
}

/** Keeps users in memory. */
export class UserStore {
  private users: User[] = [];

  save(user: User): void {
    this.users.push({ ...user, total: add(user.total, 0) });
  }
}

export enum Role {
  Admin,
  Member,
}
