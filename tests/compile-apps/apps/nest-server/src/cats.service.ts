import { Injectable, NotFoundException } from "@nestjs/common";
import type { CreateCatDto } from "./create-cat.dto.js";

@Injectable()
export class CatsService {
  private readonly cats: { id: number; name: string; age: number }[] = [];

  create(dto: CreateCatDto) {
    const cat = { id: this.cats.length + 1, name: dto.name, age: dto.age };
    this.cats.push(cat);
    return cat;
  }

  findOne(id: number) {
    const cat = this.cats.find((c) => c.id === id);
    if (!cat) throw new NotFoundException(`no cat ${id}`);
    return cat;
  }
}
